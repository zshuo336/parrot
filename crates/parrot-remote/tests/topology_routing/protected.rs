// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_remote::{routed_wire::RoutedWireEndpoint, wire_protection::WirePair};
use std::path::Path;

const SOURCE: &str = "source.test";
const HUB: &str = "hub.test";
const TARGET: &str = "target.test";
const ADDRESS: &str = "parrot://target.test/echo";
const VALUE: u64 = 0x646562746c656467;

struct Lookup(RoutedWireEndpoint);
#[async_trait::async_trait]
impl LocalLookup for Lookup {
    async fn lookup(&self, path: &str) -> Option<BoxedActorRef> {
        (path == "/echo").then(|| self.0.clone_boxed())
    }
}

fn pair(peer: &str, file: &Path) -> WirePair {
    WirePair::from_file(peer.into(), file).unwrap()
}

#[tokio::test]
async fn routed_ask_authenticates_endpoints_through_a_keyless_native_hub() {
    let tmp = tempfile::tempdir().unwrap();
    let key = tmp.path().join("key");
    let wrong = tmp.path().join("other");
    std::fs::write(&key, [7; 32]).unwrap();
    std::fs::write(&wrong, [9; 32]).unwrap();
    let ca = pki::Pki::new().with_hub(HUB);
    let cfg = |id, role| {
        let mut cfg = RemoteConfig::tcp(id, Some("127.0.0.1:0".parse().unwrap()))
            .with_mtls(ca.node(id), [])
            .with_role(role);
        cfg.heartbeat_enabled = false;
        cfg
    };
    let (capture, mut events) = FrameCapture::channel(CaptureLimits::default()).unwrap();
    let (sent_records, received_records) = std::sync::mpsc::channel();
    let recorded = std::thread::spawn(move || {
        let mut frames = Vec::new();
        while let Some(event) = events.blocking_recv() {
            if event.frame.type_key == "bin:parrot.RoutedWire#v1" {
                let carrier = if event.frame.header.frame_type == frame_type::ASK {
                    event.frame.split_reply_to().unwrap().1
                } else {
                    event.frame.payload.clone()
                };
                if event.direction == CaptureDirection::Tx
                    && event.wire.peer_node.as_deref() == Some(TARGET)
                    && event.frame.header.frame_type == frame_type::ASK
                    && carrier.first() == Some(&2)
                {
                    sent_records.send(carrier.clone()).unwrap();
                }
                assert!(!event
                    .frame
                    .payload
                    .windows(8)
                    .any(|w| w == VALUE.to_le_bytes()));
                frames.push((
                    event.direction,
                    event.wire.peer_node.unwrap(),
                    event.frame.header.hop_count,
                    event.frame.header.frame_type,
                    carrier,
                ));
            }
        }
        frames
    });
    let mut origin = cfg(SOURCE, TopologyRole::Normal);
    origin.topology.mode = TopologyMode::Hub;
    let source = RemoteActorSystem::new(origin, Arc::new(Echo::default())).unwrap();
    let no_business = Echo::default();
    let hub = RemoteActorSystem::new(
        cfg(HUB, TopologyRole::Hub).with_capture(capture.clone()),
        Arc::new(no_business.clone()),
    )
    .unwrap();
    let ledger = Echo::default();
    let endpoint =
        RoutedWireEndpoint::new(ADDRESS, Arc::new(ledger.clone()), pair(SOURCE, &key)).unwrap();
    assert!(endpoint.stop().await.is_err());
    assert_eq!(ledger.0.load(Ordering::SeqCst), 0);
    let target = RemoteActorSystem::new(
        cfg(TARGET, TopologyRole::Normal),
        Arc::new(Lookup(endpoint)),
    )
    .unwrap();
    for s in [&source, &hub, &target] {
        s.start().await.unwrap();
    }
    multi_hub::connect(&target, &hub).await;
    multi_hub::connect(&source, &hub).await;
    let timeout = Duration::from_secs(3);
    let client = source.routed_wire_ref(ADDRESS, pair(TARGET, &key)).unwrap();
    let reply = client.ask(Box::new(Ping(VALUE)), timeout).await.unwrap();
    assert_eq!(reply.downcast_ref::<Ping>().unwrap().0, VALUE);
    let recorded_call = received_records.recv_timeout(timeout).unwrap();
    let duplicate = parrot_remote::codec_registry::CodecRegistry::global()
        .decode_incoming("bin:parrot.RoutedWire#v1", &recorded_call)
        .unwrap();
    assert!(source
        .remote_ref(ADDRESS)
        .unwrap()
        .send_with_timeout(duplicate, Some(timeout))
        .await
        .is_err());
    let invalid = source
        .routed_wire_ref(ADDRESS, pair(TARGET, &wrong))
        .unwrap();
    assert!(invalid.ask(Box::new(Ping(1)), timeout).await.is_err());
    assert!(source
        .remote_ref(ADDRESS)
        .unwrap()
        .send_with_timeout(Box::new(Ping(2)), Some(timeout))
        .await
        .is_err());
    let reply = client
        .ask(Box::new(Ping(VALUE + 1)), timeout)
        .await
        .unwrap();
    assert_eq!(reply.downcast_ref::<Ping>().unwrap().0, VALUE + 1);
    for s in [&source, &target, &hub] {
        s.shutdown().await.unwrap();
    }
    capture.close();
    let frames = recorded.join().unwrap();
    for (direction, peer, hop, ft) in [
        (CaptureDirection::Rx, SOURCE, 0, frame_type::ASK),
        (CaptureDirection::Tx, TARGET, 1, frame_type::ASK),
        (CaptureDirection::Rx, TARGET, 0, frame_type::REPLY),
        (CaptureDirection::Tx, SOURCE, 0, frame_type::REPLY),
    ] {
        let n = frames
            .iter()
            .filter(|(d, p, h, t, _)| (*d, p.as_str(), *h, *t) == (direction, peer, hop, ft))
            .count();
        assert!(n >= 4, "{peer}, {direction:?}, {ft}: {frames:?}");
    }
    for (ft, from, to) in [
        (frame_type::ASK, SOURCE, TARGET),
        (frame_type::REPLY, TARGET, SOURCE),
    ] {
        let carriers = |direction, peer| {
            frames
                .iter()
                .filter(|(d, p, _, t, _)| *d == direction && p == peer && *t == ft)
                .map(|(_, _, _, _, data)| data)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            carriers(CaptureDirection::Rx, from),
            carriers(CaptureDirection::Tx, to)
        );
    }
    assert_eq!(capture.stats().lost, 0);
    assert!(no_business.1.lock().unwrap().is_empty());
    assert_eq!(*ledger.1.lock().unwrap(), [VALUE, VALUE + 1]);
    eprintln!(
        "protected ASK: hub carrier frames {}, zero capture loss; target ledger {:?}",
        frames.len(),
        ledger.1.lock().unwrap()
    );
}
