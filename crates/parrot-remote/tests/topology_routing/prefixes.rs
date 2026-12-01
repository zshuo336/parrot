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
