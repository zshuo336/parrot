// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_remote::RemoteActorRef;

const SOURCE: &str = "source.test";
const INLET: &str = "inlet.test";
const MIDDLE: &str = "middle.test";
const BORDER: &str = "border.test";
const WORKER: &str = "worker.test";
const ROOT: &str = "parrot://worker.test/";
const PATH: &str = "parrot://worker.test/echo";
const TIMEOUT: Duration = Duration::from_secs(3);

async fn wait_route(system: &RemoteActorSystem, prefix: Option<&str>) {
    tokio::time::timeout(TIMEOUT, async {
        loop {
            if system
                .learned_prefix_route(PATH)
                .as_ref()
                .map(|r| r.prefix.as_str())
                == prefix
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("prefix failed to converge");
}

async fn unreachable(actor: &RemoteActorRef, n: u64) {
    let error = actor
        .send_with_timeout(Box::new(Ping(n)), Some(TIMEOUT))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("no route"), "{error}");
}

#[tokio::test]
async fn sparse_certified_relays_publish_reflect_and_withdraw_actor_prefixes() {
    let ca = pki::Pki::new().with_hub(INLET).with_hub(MIDDLE);
    let (capture, mut rx) = FrameCapture::channel(CaptureLimits::default()).unwrap();
    let recording = std::thread::spawn(move || {
        let mut edges = std::collections::BTreeMap::new();
        while let Some(event) = rx.blocking_recv() {
            if event.direction == CaptureDirection::Tx
                && event.frame.path == PATH
                && matches!(
                    event.frame.header.frame_type,
                    frame_type::ASK | frame_type::TELL
                )
                && parrot_remote::ordered::business_frame(event.frame)
                    .unwrap()
                    .is_some()
            {
                *edges
                    .entry((
                        event.wire.local_node,
                        event.wire.peer_node.unwrap(),
                        event.wire.hop_count,
                    ))
                    .or_insert(0) += 1;
            }
        }
        edges
    });
    let calls = Echo::default();
    let make = |id, role| {
        let creds = if role == TopologyRole::Border {
            ca.node_with_grant(id, Some("parrot-role:border"))
        } else {
            ca.node(id)
        };
        let listen = matches!(role, TopologyRole::Hub | TopologyRole::Border);
        let mut config = RemoteConfig::tcp(id, listen.then(|| "127.0.0.1:0".parse().unwrap()))
            .with_capture(capture.clone())
            .with_role(role)
            .with_mtls(creds, []);
        config.topology.mode = TopologyMode::Hub;
        config.topology.relay_fallback = false;
        config.swim.gossip_interval = Duration::from_millis(25);
        config.swim.probe_interval = Duration::from_secs(30);
        RemoteActorSystem::new(
            config,
            Arc::new(if id == WORKER {
                calls.clone()
            } else {
                Echo::default()
            }),
        )
        .unwrap()
    };
    let source = make(SOURCE, TopologyRole::Normal);
    let inlet = make(INLET, TopologyRole::Hub);
    let middle = make(MIDDLE, TopologyRole::Hub);
    let border = make(BORDER, TopologyRole::Border);
    let worker = make(WORKER, TopologyRole::Normal);
    for node in [&source, &inlet, &middle, &border, &worker] {
        node.start().await.unwrap();
    }
    for (a, b) in [
        (&source, &inlet),
        (&inlet, &middle),
        (&middle, &border),
        (&worker, &border),
    ] {
        multi_hub::connect(a, b).await;
    }
    let actor = source.remote_ref(PATH).unwrap();
    unreachable(&actor, 0).await;
    assert!(worker.publish_route_prefix(ROOT).is_err());
    border.publish_route_prefix(ROOT).unwrap();
    border.publish_route_prefix(PATH).unwrap();
    wait_route(&inlet, Some(PATH)).await;
    let route = inlet.learned_prefix_route(PATH).unwrap();
    assert_eq!((route.next_hop.as_str(), route.cost), (MIDDLE, 2));
    assert_eq!(
        inlet
            .learned_prefix_route("parrot://worker.test/echo2")
            .unwrap()
            .prefix,
        ROOT
    );
    multi_hub::exchange(&actor, &calls, 10).await;
    assert!(border.withdraw_route_prefix(PATH));
    wait_route(&inlet, Some(ROOT)).await;
    multi_hub::exchange(&actor, &calls, 20).await;
    assert!(border.withdraw_route_prefix(ROOT));
    wait_route(&inlet, None).await;
    unreachable(&actor, 30).await;
    border.publish_route_prefix(PATH).unwrap();
    wait_route(&inlet, Some(PATH)).await;
    // Retire the worker link while all relay links stay live, then reconnect.
    worker.links_snapshot().await[0].1.close();
    wait_route(&inlet, None).await;
    unreachable(&actor, 40).await;
    multi_hub::connect(&worker, &border).await;
    wait_route(&inlet, Some(PATH)).await;
    multi_hub::exchange(&actor, &calls, 50).await;
    // Complete the triangle. The inlet now prefers the shorter path, and
    // withdrawing in a cycle must retire both the direct and reflected views.
    multi_hub::connect(&inlet, &border).await;
    tokio::time::timeout(TIMEOUT, async {
        while inlet
            .learned_prefix_route(PATH)
            .is_none_or(|r| r.next_hop != BORDER)
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    multi_hub::exchange(&actor, &calls, 60).await;
    assert!(border.withdraw_route_prefix(PATH));
    wait_route(&inlet, None).await;
    wait_route(&middle, None).await;
    unreachable(&actor, 70).await;
    for node in [&source, &inlet, &middle, &border, &worker] {
        node.shutdown().await.unwrap();
    }
    capture.close();
    let edges = recording.join().unwrap();
    let mut delivered = calls.1.lock().unwrap().clone();
    delivered.sort_unstable();
    assert_eq!(delivered, [10, 11, 12, 20, 21, 22, 50, 51, 52, 60, 61, 62]);
    assert_eq!(capture.stats().lost, 0);
    let expected = [
        (SOURCE, INLET, 0, 16),
        (INLET, BORDER, 1, 3),
        (BORDER, WORKER, 2, 3),
        (INLET, MIDDLE, 1, 9),
        (MIDDLE, BORDER, 2, 9),
        (BORDER, WORKER, 3, 9),
    ]
    .into_iter()
    .map(|(a, b, h, n)| ((a.to_owned(), b.to_owned(), h), n))
    .collect();
    assert_eq!(edges, expected);
    eprintln!("edges={edges:?} worker={delivered:?} lost=0");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn full_cluster_workers_deliver_withdraw_and_reconnect() {
    const COUNT: usize = 199;
    const LIMIT: Duration = Duration::from_secs(10);
    let ca = pki::Pki::new()
        .with_hub(INLET)
        .with_hub(BORDER)
        .with_hub(MIDDLE);
    let make = |id: &str, role, echo: Echo| {
        let bind = (role == TopologyRole::Hub).then(|| "127.0.0.1:0".parse().unwrap());
        let mut config = RemoteConfig::tcp(id, bind)
            .with_role(role)
            .with_mtls(ca.node(id), []);
        config.topology.mode = TopologyMode::Hub;
        config.topology.relay_fallback = false;
        RemoteActorSystem::new(config, Arc::new(echo)).unwrap()
    };
    let inlet = make(INLET, TopologyRole::Hub, Echo::default());
    let border = make(BORDER, TopologyRole::Hub, Echo::default());
    let source = make("a-source.test", TopologyRole::Normal, Echo::default());
    for node in [&inlet, &border, &source] {
        node.start().await.unwrap();
    }
    multi_hub::connect(&source, &inlet).await;
    let mut workers = Vec::new();
    for i in 1..=COUNT {
        let id = format!("fold-c0-n{i}");
        let prefix = format!("parrot://{id}/");
        border.publish_route_prefix(&prefix).unwrap();
        let echo = Echo::default();
        let worker = make(&id, TopologyRole::Normal, echo.clone());
        worker.start().await.unwrap();
        multi_hub::connect(&worker, &border).await;
        workers.push((worker, echo, prefix));
    }
    let wait_all = || async {
        tokio::time::timeout(LIMIT, async {
            while workers.iter().any(|(_, _, prefix)| {
                inlet
                    .learned_prefix_route(prefix)
                    .is_none_or(|r| r.next_hop != BORDER)
            }) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("all 199 worker prefixes must converge");
    };
    let start = std::time::Instant::now();
    multi_hub::connect(&inlet, &border).await;
    wait_all().await;
    println!("first_full_view_ms={}", start.elapsed().as_millis());
    for (i, (_, echo, prefix)) in workers.iter().enumerate() {
        let value = i as u64 + 1;
        let actor = source.remote_ref(&format!("{prefix}echo")).unwrap();
        let reply = actor
            .send_with_timeout(Box::new(Ping(value)), Some(LIMIT))
            .await
            .unwrap();
        assert_eq!(reply.downcast_ref::<Ping>().unwrap().0, value);
        assert_eq!(*echo.1.lock().unwrap(), [value]);
    }
    let (_, last, withdrawn) = workers.last().unwrap();
    assert!(border.withdraw_route_prefix(withdrawn));
    tokio::time::timeout(LIMIT, async {
        while inlet.learned_prefix_route(withdrawn).is_some() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("withdrawn prefix persisted");
    let actor = source.remote_ref(&format!("{withdrawn}echo")).unwrap();
    unreachable(&actor, 999).await;
    assert_eq!(*last.1.lock().unwrap(), [COUNT as u64]);
    assert!(workers[..COUNT - 1]
        .iter()
        .all(|(_, _, prefix)| inlet.learned_prefix_route(prefix).is_some()));
    inlet
        .links_snapshot()
        .await
        .into_iter()
        .find(|(id, _, _)| id == BORDER)
        .unwrap()
        .1
        .close();
    tokio::time::timeout(LIMIT, async {
        while workers
            .iter()
            .any(|(_, _, prefix)| inlet.learned_prefix_route(prefix).is_some())
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("closed peer retained routes");
    border.publish_route_prefix(withdrawn).unwrap();
    let reconnect = std::time::Instant::now();
    multi_hub::connect(&inlet, &border).await;
    wait_all().await;
    println!(
        "reconnected_full_view_ms={}",
        reconnect.elapsed().as_millis()
    );
    multi_hub::exchange(&actor, last, 1000).await;
    // Fill the remaining slots with reflected subtrees whose names sort before
    // every local worker. The third hub must still see all attached workers.
    let reflected: Vec<_> = (0..COUNT)
        .map(|i| format!("parrot://a-source.test/echo/r{i:03}"))
        .collect();
    for prefix in &reflected {
        inlet.publish_route_prefix(prefix).unwrap();
    }
    tokio::time::timeout(LIMIT, async {
        while reflected
            .iter()
            .any(|p| border.learned_prefix_route(p).is_none())
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("neighbor did not receive competing prefixes");
    let observer = make(MIDDLE, TopologyRole::Hub, Echo::default());
    observer.start().await.unwrap();
    multi_hub::connect(&observer, &border).await;
    tokio::time::timeout(LIMIT, async {
        while workers
            .iter()
            .any(|(_, _, p)| observer.learned_prefix_route(p).is_none())
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("reflected routes displaced locally attached workers");
    let remaining = parrot_remote::MAX_ROUTE_PREFIXES - COUNT;
    for (i, prefix) in reflected.iter().enumerate() {
        assert_eq!(
            observer.learned_prefix_route(prefix).is_some(),
            i < remaining
        );
    }
    observer.shutdown().await.unwrap();
    for (worker, _, _) in workers {
        worker.shutdown().await.unwrap();
    }
    source.shutdown().await.unwrap();
    inlet.shutdown().await.unwrap();
    border.shutdown().await.unwrap();
}

#[tokio::test]
async fn byte_limited_relay_keeps_reachable_short_subtrees() {
    const LOCAL: &str = "local.test";
    let ca = pki::Pki::new()
        .with_hub(INLET)
        .with_hub(MIDDLE)
        .with_hub(BORDER);
    let calls = Echo::default();
    let make = |id: &str, hub: bool| {
        let role = if hub {
            TopologyRole::Hub
        } else {
            TopologyRole::Normal
        };
        let mut config = RemoteConfig::tcp(id, hub.then(|| "127.0.0.1:0".parse().unwrap()))
            .with_role(role)
            .with_mtls(ca.node(id), []);
        config.topology.mode = TopologyMode::Hub;
        config.topology.relay_fallback = false;
        config.swim.gossip_interval = Duration::from_millis(25);
        RemoteActorSystem::new(
            config,
            Arc::new(if id == WORKER {
                calls.clone()
            } else {
                Echo::default()
            }),
        )
        .unwrap()
    };
    let inlet = make(INLET, true);
    let middle = make(MIDDLE, true);
    let border = make(BORDER, true);
    let local = make(LOCAL, false);
    let worker = make(WORKER, false);
    for node in [&inlet, &middle, &border, &local, &worker] {
        node.start().await.unwrap();
    }
    // On the middle hub, these leave one route slot and 447 budgeted bytes.
    for n in 0..255 {
        let mut prefix = format!("parrot://{LOCAL}/user/{n:03}/");
        prefix.push_str(&"x".repeat(160 - prefix.len()));
        middle.publish_route_prefix(&prefix).unwrap();
    }
    let long = format!("parrot://{WORKER}/aaa/{}end", "segment/".repeat(120));
    border.publish_route_prefix(&long).unwrap();
    border.publish_route_prefix(PATH).unwrap();
    multi_hub::connect(&local, &middle).await;
    multi_hub::connect(&worker, &border).await;
    multi_hub::connect(&middle, &border).await;
    wait_route(&middle, Some(PATH)).await;
    assert!(middle.learned_prefix_route(&long).is_some());
    multi_hub::connect(&inlet, &middle).await;
    wait_route(&inlet, Some(PATH)).await;
    assert!(inlet.learned_prefix_route(&long).is_none());
    let actor = inlet.remote_ref(PATH).unwrap();
    multi_hub::exchange(&actor, &calls, 100).await;
    assert!(border.withdraw_route_prefix(PATH));
    wait_route(&inlet, None).await;
    unreachable(&actor, 200).await;
    let mut received = calls.1.lock().unwrap().clone();
    received.sort_unstable();
    assert_eq!(received, [100, 101, 102]);
    for node in [&worker, &local, &border, &middle, &inlet] {
        node.shutdown().await.unwrap();
    }
}
