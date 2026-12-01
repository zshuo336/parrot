// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_remote::transport::{FrameSender, RuntimeKnobs};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

async fn wait_rtt(peer: &FrameSender, slow: bool) -> Duration {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(rtt) = peer.heartbeat_rtt() {
                if (slow && rtt >= Duration::from_millis(20))
                    || (!slow && rtt < Duration::from_millis(1))
                {
                    return rtt;
                }
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("fresh heartbeat sample on actual direct connection")
}

async fn run(threshold: &str) {
    const HUB: &str = "relay.test";
    const TARGET: &str = "destination.test";
    let ca = pki::Pki::new().with_hub(HUB);
    let calls = Echo::default();
    let mut file = tempfile::NamedTempFile::new().unwrap();
    std::io::Write::write_all(
        &mut file,
        format!("[mesh]\ndirect_min_qos = \"{threshold}\"\n").as_bytes(),
    )
    .unwrap();
    let resolved = ParrotConfig::builder()
        .remote_node_id("source.test")
        .load_file(file.path())
        .unwrap()
        .build()
        .unwrap();
    let (capture, mut rx) = FrameCapture::channel(CaptureLimits::default()).unwrap();
    let recording = std::thread::spawn(move || {
        let mut peers = Vec::new();
        while let Some(event) = rx.blocking_recv() {
            if event.direction == CaptureDirection::Tx
                && matches!(
                    event.frame.header.frame_type,
                    frame_type::ASK | frame_type::TELL
                )
                && event.frame.path == "parrot://destination.test/echo"
                && parrot_remote::ordered::business_frame(event.frame)
                    .unwrap()
                    .is_some()
            {
                peers.push(event.wire.peer_node.unwrap());
            }
        }
        peers
    });
    let source_cfg = RemoteConfig::from_resolved(&resolved)
        .unwrap()
        .with_mtls(ca.node("source.test"), [])
        .with_capture(capture.clone())
        .with_knobs(RuntimeKnobs {
            heartbeat_interval: Duration::from_millis(100),
            ..Default::default()
        });
    let source = RemoteActorSystem::new(source_cfg, Arc::new(Echo::default())).unwrap();
    let node = |name, role, echo: &Echo| {
        let mut cfg = RemoteConfig::tcp(name, Some("127.0.0.1:0".parse().unwrap()))
            .with_role(role)
            .with_mtls(ca.node(name), []);
        cfg.heartbeat_enabled = false; // It still echoes the origin's heartbeats.
        RemoteActorSystem::new(cfg, Arc::new(echo.clone())).unwrap()
    };
    let hub = node(HUB, TopologyRole::Hub, &Echo::default());
    let target = node(TARGET, TopologyRole::Normal, &calls);
    for n in [&hub, &target, &source] {
        n.start().await.unwrap();
    }
    multi_hub::connect(&target, &hub).await;
    multi_hub::connect(&source, &hub).await;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = listener.local_addr().unwrap();
    let target_addr = target.local_addr().unwrap();
    let delay_ms = Arc::new(AtomicUsize::new(25));
    let delay = delay_ms.clone();
    let proxy = tokio::spawn(async move {
        let (mut outside, _) = listener.accept().await.unwrap();
        let mut inside = TcpStream::connect(target_addr).await.unwrap();
        inside.set_nodelay(true).unwrap();
        outside.set_nodelay(true).unwrap();
        let (mut source_rd, mut source_wr) = outside.split();
        let (mut target_rd, mut target_wr) = inside.split();
        let reverse = async {
            let mut buf = [0; 8192];
            loop {
                let n = target_rd.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                let ms = delay.load(Ordering::Relaxed);
                if ms != 0 {
                    tokio::time::sleep(Duration::from_millis(ms as u64)).await;
                }
                source_wr.write_all(&buf[..n]).await?;
            }
            Ok::<(), std::io::Error>(())
        };
        tokio::select! {
            _ = reverse => {},
            _ = tokio::io::copy(&mut source_rd, &mut target_wr) => {},
        }
    });
    source
        .connect(&NodeAddr::tcp(TARGET, proxy_addr))
        .await
        .unwrap();
    let (_, peer, _) = source
        .links_snapshot()
        .await
        .into_iter()
        .find(|(id, _, _)| id == TARGET)
        .unwrap();
    let actor = source.remote_ref("parrot://destination.test/echo").unwrap();
    let slow = wait_rtt(&peer, true).await;
    multi_hub::exchange(&actor, &calls, 10).await;
    delay_ms.store(0, Ordering::Relaxed);
    let fast = wait_rtt(&peer, false).await;
    multi_hub::exchange(&actor, &calls, 20).await;
    delay_ms.store(25, Ordering::Relaxed);
    wait_rtt(&peer, true).await;
    // Take away the alternative while the direct path is still above threshold.
    source
        .links_snapshot()
        .await
        .into_iter()
        .find(|(id, _, _)| id == HUB)
        .unwrap()
        .1
        .close();
    multi_hub::exchange(&actor, &calls, 30).await;
    for n in [&source, &target, &hub] {
        n.shutdown().await.unwrap();
    }
    proxy.await.unwrap();
    capture.close();
    let peers = recording.join().unwrap();
    eprintln!("{threshold}: slow={slow:?} fast={fast:?} peers={peers:?}");
    assert_eq!(capture.stats().lost, 0);
    let first = if threshold == "lan" { HUB } else { TARGET };
    let expected: Vec<_> = [first, TARGET, TARGET]
        .into_iter()
        .flat_map(|p| [p; 3])
        .collect();
    assert_eq!(peers, expected);
    let mut delivered = calls.1.lock().unwrap().clone();
    delivered.sort_unstable();
    assert_eq!(delivered, [10, 11, 12, 20, 21, 22, 30, 31, 32]);
}

#[tokio::test]
async fn hybrid_uses_measured_direct_rtt_for_each_send() {
    for threshold in ["lan", "wan"] {
        run(threshold).await;
    }
}
