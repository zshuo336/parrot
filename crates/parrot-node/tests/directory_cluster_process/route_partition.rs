// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_node::{NGetTotal, NInc, NTotal};
use parrot_remote::{
    capture::{CaptureDirection, CaptureLimits, FrameCapture},
    frame::frame_type,
    RemoteActorRef,
};
use tokio::sync::watch;

const VOTERS: [&str; 3] = ["first.test", "second.test", "third.test"];
const WORKER: &str = "worker.test";
const WRITER: &str = "writer.test";
const GROUP: &str = "routes";
const PATH: &str = "parrot://worker.test/user/counter";
const WAIT: Duration = Duration::from_secs(6);

fn transport(root: &Path, capture: Option<FrameCapture>) -> Arc<RemoteActorSystem> {
    let mut cfg = RemoteConfig::tcp(WRITER, None).with_mtls(
        TlsConfig {
            cert_pem: std::fs::read(root.join("writer.test.pem")).unwrap(),
            key_pem: std::fs::read(root.join("writer.test.key")).unwrap(),
            ca_pem: std::fs::read(root.join("ca.pem")).unwrap(),
        },
        [],
    );
    cfg.heartbeat_enabled = false;
    cfg.topology.mode = parrot_remote::topology::TopologyMode::Mesh;
    cfg.capture = capture;
    RemoteActorSystem::new(cfg, Arc::new(Empty)).unwrap()
}

async fn leader(client: &DirectoryClient, routes: &[NodeAddr], exclude: Option<usize>) -> usize {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            for (i, route) in routes.iter().enumerate() {
                if Some(i) != exclude
                    && client
                        .query_linearizable(
                            route,
                            &DirQuery::Resolve {
                                prefix_or_node: WORKER.into(),
                            },
                            Duration::from_millis(400),
                        )
                        .await
                        .is_ok()
                {
                    return i;
                }
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .expect("no voter confirmed a quorum read")
}

async fn apply(client: &DirectoryClient, voter: &NodeAddr, id: &str, cmd: DirCmd) {
    assert!(matches!(
        client.submit_and_wait(voter, id, &cmd, WAIT).await.unwrap(),
        DirectoryRequestStatus::Applied { .. }
    ));
}

async fn total(actor: &RemoteActorRef) -> u64 {
    actor
        .send_with_timeout(Box::new(NGetTotal), Some(WAIT))
        .await
        .unwrap()
        .downcast::<NTotal>()
        .unwrap()
        .0
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_minority_issuer_cannot_keep_business_on_a_superseded_endpoint() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    certificates_for_clients(root, &VOTERS, &[WRITER, WORKER]);
    let mut ports = cluster::reserve_ports(5);
    let routes: Vec<_> = VOTERS
        .iter()
        .copied()
        .chain([WORKER, WORKER])
        .zip(&ports)
        .map(|(id, port)| NodeAddr::tcp(id, port.as_ref().unwrap().local_addr().unwrap()))
        .collect();
    let mut children = Vec::new();
    let mut switches = Vec::new();
    let mut peers = vec![Vec::new(); 3];
    for i in 0..3 {
        for j in i + 1..3 {
            let (switch, state) = watch::channel(false);
            for (from, to) in [(i, j), (j, i)] {
                let proxy = network_partition::relay(&routes[to], state.clone()).await;
                peers[from].push(format!("tcp://{}@{}", proxy.node_id, proxy.addr));
            }
            switches.push((i, j, switch));
        }
    }
    for (i, node) in routes.iter().enumerate() {
        let id = &node.node_id;
        let mut conf = format!(
            "[remote.node]\nnode_id={id:?}\nbind={:?}\n",
            node.addr.to_string()
        );
        let voter = i < VOTERS.len();
        if voter {
            conf.push_str("topology_role='directory'\n");
        }
        conf.push_str(&format!("[remote.security]\nmode='mtls'\nadmin_nodes=[{WRITER:?}]\ncert_path={:?}\nkey_path={:?}\nca_path={:?}\n",
            root.join(format!("{id}.pem")),root.join(format!("{id}.key")),root.join("ca.pem")));
        if voter {
            let data = root.join(id);
            std::fs::create_dir(&data).unwrap();
            conf.push_str(&format!("[remote.directory]\ngroup={GROUP:?}\nstorage_dir={data:?}\npeers={:?}\nelection_ms=1200\nheartbeat_ms=100\nrpc_timeout_ms=500\n", peers[i]));
        }
        let file = root.join(format!("{i}.toml"));
        std::fs::write(&file, conf).unwrap();
        drop(ports[i].take());
        children.push(
            launch_command(&file)
                .env("PARROT_ACTORS", if voter { "echo" } else { "counter" })
                .spawn()
                .unwrap(),
        );
    }
    for child in &mut children {
        ready(child).await;
    }
    let admin = transport(root, None);
    admin.start().await.unwrap();
    let directory = DirectoryClient::new(admin.clone(), GROUP).unwrap();
    let voters = &routes[..3];
    let old = leader(&directory, voters, None).await;
    let mapping = |i: usize| DirCmd::Upsert {
        node: WORKER.into(),
        endpoints: vec![format!("tcp://{}", routes[i].addr)],
    };
    apply(&directory, &routes[old], "old", mapping(3)).await;
    let (capture, mut frames) = FrameCapture::channel(CaptureLimits::default()).unwrap();
    let observed = std::thread::spawn(move || {
        let mut queries = Vec::new();
        while let Some(event) = frames.blocking_recv() {
            if event.direction == CaptureDirection::Tx
                && event.frame.header.frame_type == frame_type::RESOLVE_Q
            {
                queries.push(event.wire.peer_node.unwrap());
            }
        }
        queries
    });
    let business = transport(root, Some(capture.clone()));
    business.start().await.unwrap();
    business.connect(&routes[old]).await.unwrap();
    let prior = business.links_snapshot().await[0].1.clone();
    let actor = business.remote_ref(PATH).unwrap();
    assert_eq!(
        actor
            .send_with_timeout(Box::new(NInc(10)), Some(WAIT))
            .await
            .unwrap()
            .downcast::<NTotal>()
            .unwrap()
            .0,
        10
    );
    let fetched = tokio::time::Instant::now();
    let old_worker = business
        .links_snapshot()
        .await
        .into_iter()
        .find(|(id, _, _)| id == WORKER)
        .unwrap()
        .1;
    for (i, r) in voters.iter().enumerate() {
        if i != old {
            business.connect(r).await.unwrap();
        }
    }
    for (i, j, switch) in &switches {
        if *i == old || *j == old {
            switch.send(true).unwrap();
        }
    }
    let new = leader(&directory, voters, Some(old)).await;
    apply(&directory, &routes[new], "new", mapping(4)).await;
    assert!(directory
        .query_linearizable(
            &routes[old],
            &DirQuery::Resolve {
                prefix_or_node: WORKER.into()
            },
            Duration::from_millis(500)
        )
        .await
        .is_err());
    tokio::time::sleep_until(fetched + Duration::from_millis(2100)).await;
    assert!(
        !prior.is_closed() && !old_worker.is_closed(),
        "partition must leave both client sessions alive"
    );
    let refresh = tokio::time::Instant::now();
    let reply = actor
        .send_with_timeout(Box::new(NInc(20)), Some(Duration::from_secs(1)))
        .await
        .unwrap();
    assert_eq!(
        reply.downcast::<NTotal>().unwrap().0,
        20,
        "migration wrote to the isolated issuer's old endpoint"
    );
    let refresh_ms = refresh.elapsed().as_millis();
    actor
        .deliver_with_ack(Box::new(NInc(1)), WAIT)
        .await
        .unwrap();
    actor.deliver(Box::new(NInc(2))).await.unwrap();
    tokio::time::timeout(WAIT, async {
        while total(&actor).await != 23 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let issuer = business
        .links_snapshot()
        .await
        .into_iter()
        .find(|(id, _, _)| id == &routes[new].node_id)
        .unwrap()
        .1;
    apply(
        &directory,
        &routes[new],
        "remove",
        DirCmd::Remove {
            node: WORKER.into(),
        },
    )
    .await;
    tokio::time::timeout(WAIT, async {
        while business
            .ingress
            .cached_resolve(&issuer, WORKER, std::time::Instant::now())
            .is_some()
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(actor
        .send_with_timeout(Box::new(NInc(100)), Some(WAIT))
        .await
        .is_err());
    assert!(!prior.is_closed());
    for (target, expected) in [(3, 10), (4, 23)] {
        let probe = transport(root, None);
        probe.start().await.unwrap();
        probe.connect(&routes[target]).await.unwrap();
        assert_eq!(total(&probe.remote_ref(PATH).unwrap()).await, expected);
        probe.shutdown().await.unwrap();
    }
    business.shutdown().await.unwrap();
    admin.shutdown().await.unwrap();
    for child in &mut children {
        child.kill().await.unwrap();
        child.wait().await.unwrap();
    }
    capture.close();
    let queries = observed.join().unwrap();
    assert_eq!(capture.stats().lost, 0);
    assert_eq!(queries[0], VOTERS[old]);
    assert!(queries[1..].contains(&VOTERS[old].to_string()));
    assert!(queries[1..].contains(&VOTERS[new].to_string()));
    eprintln!("old={} new={} refresh_ms={refresh_ms} queries={queries:?} counters=[10,23] deleted_write=rejected lost=0",VOTERS[old],VOTERS[new]);
}
