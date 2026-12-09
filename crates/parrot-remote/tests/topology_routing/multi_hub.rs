// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_remote::{security::PeerAuthentication, RemoteActorRef};

const NORTH: &str = "north.test";
const SOUTH: &str = "south.test";
const TIMEOUT: Duration = Duration::from_secs(3);

pub(super) async fn connect(from: &Arc<RemoteActorSystem>, to: &RemoteActorSystem) {
    from.connect(&NodeAddr::tcp(&to.config.node_id, to.local_addr().unwrap()))
        .await
        .unwrap();
    tokio::time::timeout(TIMEOUT, async {
        loop {
            if to.links_snapshot().await.iter().any(|(id, peer, _)| {
                *id == from.config.node_id
                    && !peer.is_closed()
                    && peer.authentication() == PeerAuthentication::MutualTls
            }) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

pub(super) async fn exchange(actor: &RemoteActorRef, calls: &Echo, first: u64) {
    let reply = actor
        .send_with_timeout(Box::new(Ping(first)), Some(TIMEOUT))
        .await
        .unwrap();
    assert_eq!(reply.downcast_ref::<Ping>().unwrap().0, first);
    actor
        .deliver_with_options(
            Box::new(Ping(first + 1)),
            parrot_api::message::MessageOptions {
                timeout: Some(TIMEOUT),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    actor
        .deliver_with_ack(Box::new(Ping(first + 2)), TIMEOUT)
        .await
        .unwrap();
    tokio::time::timeout(TIMEOUT, async {
        while !calls.1.lock().unwrap().contains(&(first + 1)) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

async fn run(mode: TopologyMode) {
    let ca = pki::Pki::new().with_hub(NORTH).with_hub(SOUTH);
    let (capture, mut receiver) = FrameCapture::channel(CaptureLimits::default()).unwrap();
    let recording = std::thread::spawn(move || {
        let mut peers = Vec::new();
        while let Some(event) = receiver.blocking_recv() {
            if event.direction == CaptureDirection::Tx
                && matches!(
                    event.frame.header.frame_type,
                    frame_type::ASK | frame_type::TELL
                )
                && event.frame.path.ends_with("/echo")
                && parrot_remote::ordered::business_frame(event.frame)
                    .unwrap()
                    .is_some()
            {
                peers.push(event.wire.peer_node.unwrap());
            }
        }
        peers
    });
    let system = |id: &str, role, calls: &Echo| {
        let mut config = RemoteConfig::tcp(id, Some("127.0.0.1:0".parse().unwrap()))
            .with_role(role)
            .with_mtls(ca.node(id), []);
        config.heartbeat_enabled = false;
        if id == "source.test" {
            config.topology.mode = mode;
            config.topology.relay_fallback = mode == TopologyMode::Hybrid;
            config = config.with_capture(capture.clone());
        }
        RemoteActorSystem::new(config, Arc::new(calls.clone())).unwrap()
    };
    let first = Echo::default();
    let second = Echo::default();
    let north_calls = Echo::default();
    let source = system("source.test", TopologyRole::Normal, &Echo::default());
    let north = system(NORTH, TopologyRole::Hub, &north_calls);
    let south = system(SOUTH, TopologyRole::Hub, &Echo::default());
    let one = system("one.test", TopologyRole::Normal, &first);
    let two = system("two.test", TopologyRole::Normal, &second);
    for system in [&source, &north, &south, &one, &two] {
        system.start().await.unwrap();
    }
    for hub in [&north, &south] {
        for spoke in [&one, &two, &source] {
            connect(spoke, hub).await;
        }
    }
    // Neither a known direct peer nor a fallback hub supplies a missing actor address.
    for path in [
        "parrot://north.test",
        "parrot://",
        "parrot:///echo",
        "parrot://bad id/echo",
    ] {
        assert!(
            source.remote_ref(path).is_err(),
            "accepted invalid actor address {path:?}"
        );
    }
    let a = source.remote_ref("parrot://one.test/echo").unwrap();
    let b = source.remote_ref("parrot://two.test/echo").unwrap();
    let h = source.remote_ref("parrot://north.test/echo").unwrap();
    exchange(&a, &first, 10).await;
    exchange(&b, &second, 20).await;
    // Close the first hop for b. Reconnect in the reverse order and reuse both refs.
    let (_, peer, _) = source
        .links_snapshot()
        .await
        .into_iter()
        .find(|(id, _, _)| id == NORTH)
        .unwrap();
    peer.close();
    exchange(&b, &second, 30).await;
    connect(&source, &north).await;
    exchange(&a, &first, 40).await;
    exchange(&b, &second, 50).await;
    // Make the other hub the newest connection; the addressed hub is still one hop away.
    connect(&source, &south).await;
    exchange(&h, &north_calls, 60).await;
    for system in [&source, &one, &two, &north, &south] {
        system.shutdown().await.unwrap();
    }
    capture.close();
    let peers = recording.join().unwrap();
    assert_eq!(capture.stats().lost, 0);
    let expected_peers: Vec<_> = [SOUTH, NORTH, SOUTH, SOUTH, NORTH, NORTH]
        .into_iter()
        .flat_map(|peer| [peer; 3])
        .collect();
    assert_eq!(peers, expected_peers);
    eprintln!("{mode:?}: {peers:?}");
    for (calls, expected) in [
        (&first, vec![10, 11, 12, 40, 41, 42]),
        (&second, vec![20, 21, 22, 30, 31, 32, 50, 51, 52]),
        (&north_calls, vec![60, 61, 62]),
    ] {
        let mut observed = calls.1.lock().unwrap().clone();
        observed.sort_unstable();
        assert_eq!(observed, expected);
    }
}

#[tokio::test]
async fn authenticated_hubs_route_by_destination_and_recover() {
    for mode in [TopologyMode::Hub, TopologyMode::Hybrid] {
        run(mode).await;
    }
}
