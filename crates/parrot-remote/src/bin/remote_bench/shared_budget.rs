// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use futures::future::join_all;
use parrot_remote::{
    capture::{CaptureDirection, CaptureLimits, FrameCapture},
    frame::{flags, frame_type},
    transport::RuntimeKnobs,
    NodeAddr,
};
use std::collections::BTreeSet;

const FLOWS: usize = 4;
const COUNT: u64 = 32;

async fn exercise(frames: usize, bytes: usize) {
    let (sink, mut receipts) = mpsc::channel(1);
    sink.try_send(u64::MAX).unwrap();
    let mut cfg = RemoteConfig::tcp("sink", Some("127.0.0.1:0".parse().unwrap()));
    cfg.knobs = Some(RuntimeKnobs {
        reorder_frame_capacity: frames,
        reorder_byte_capacity: bytes,
        ..Default::default()
    });
    let (capture, mut events) = FrameCapture::channel(CaptureLimits::default()).unwrap();
    cfg.capture = Some(capture.clone());
    let server = RemoteActorSystem::new(cfg, Arc::new(EchoStub(sink))).unwrap();
    server.start().await.unwrap();
    let address = NodeAddr::tcp("sink", server.local_addr().unwrap());
    let mut clients = Vec::new();
    for flow in 0..FLOWS {
        let client = RemoteActorSystem::new(
            RemoteConfig::tcp(format!("source-{flow}"), None),
            Arc::new(ClientLookup),
        )
        .unwrap();
        client.start().await.unwrap();
        client.connect(&address).await.unwrap();
        let echo = client.remote_ref("parrot://sink/user/echo").unwrap();
        let link = client.links_snapshot().await.pop().unwrap().1;
        clients.push((client, echo, link));
    }
    let arrived = tokio::task::spawn_blocking(move || {
        let mut sources = BTreeSet::new();
        while sources.len() < FLOWS {
            let event = events.blocking_recv().expect("four incoming connections");
            if event.direction == CaptureDirection::Rx
                && event.frame.header.frame_type == frame_type::TELL
            {
                assert_ne!(event.frame.header.flags & flags::TELL_WINDOW, 0);
                sources.insert(event.wire.peer_node.clone().unwrap());
            }
        }
        assert_eq!(sources, (0..FLOWS).map(|i| format!("source-{i}")).collect());
    });
    let run = async {
        for (i, (_, echo, _)) in clients.iter().enumerate() {
            echo.deliver(Box::new(BenchPing(i as u64 * COUNT)))
                .await
                .unwrap();
        }
        arrived.await.unwrap();
        capture.close();
        for (i, (_, echo, _)) in clients.iter().enumerate() {
            let value = i as u64 + 1000;
            let reply = echo.send(Box::new(BenchPing(value))).await.unwrap();
            assert_eq!(*reply.downcast::<BenchPong>().unwrap(), BenchPong(value));
        }
        assert_eq!(receipts.recv().await, Some(u64::MAX));
        let send = join_all(
            clients
                .iter()
                .enumerate()
                .map(|(i, (_, echo, _))| async move {
                    for seq in 1..COUNT {
                        echo.deliver(Box::new(BenchPing(i as u64 * COUNT + seq)))
                            .await
                            .unwrap();
                    }
                }),
        );
        let receive = async {
            let mut next = [0; FLOWS];
            for _ in 0..FLOWS as u64 * COUNT {
                let value = receipts.recv().await.unwrap();
                let flow = (value / COUNT) as usize;
                assert_eq!(value % COUNT, next[flow]);
                next[flow] += 1;
            }
            assert_eq!(next, [COUNT; FLOWS]);
        };
        tokio::join!(send, receive);
        for (i, (client, echo, original)) in clients.iter().enumerate() {
            let current = client.links_snapshot().await.pop().unwrap().1;
            assert!(original.same_connection(&current) && !current.is_closed());
            let marker = 2000 + i as u64;
            echo.deliver(Box::new(BenchPing(marker))).await.unwrap();
            assert_eq!(receipts.recv().await, Some(marker));
        }
        assert!(receipts.try_recv().is_err());
    };
    let result = tokio::time::timeout(Duration::from_secs(10), run).await;
    capture.close();
    for (client, _, _) in clients {
        client.shutdown().await.unwrap();
    }
    server.shutdown().await.unwrap();
    result.expect("sources resume on their original connections");
}

#[tokio::test]
async fn four_sources_share_one_reorder_frame() {
    exercise(1, 64 * 1024).await;
}

#[tokio::test]
async fn four_sources_share_reorder_bytes() {
    exercise(64, 100).await;
}
