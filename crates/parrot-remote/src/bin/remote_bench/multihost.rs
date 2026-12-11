// SPDX-License-Identifier: AGPL-3.0-only
//! Opt-in, direct TCP measurement between two independent host processes.
use super::*;
use parrot_remote::{NodeAddr, RemoteActorRef};
use std::net::SocketAddr;

const SOURCES: usize = 4;
const ROUNDS: usize = 7; // Round zero holds the sink. Rounds 1..7 measure steady traffic.
const FINISH: u64 = u64::MAX - SOURCES as u64;
const DEST: &str = "direct-sink";

fn number(round: usize, flow: usize, offset: usize) -> u64 {
    ((round * SOURCES + flow) * TELL_BATCH + offset) as u64
}

fn record(round: usize, next: &mut [usize; SOURCES], value: u64) -> Result<(), String> {
    let flow = (value / TELL_BATCH as u64 % SOURCES as u64) as usize;
    if next[flow] >= TELL_BATCH || value != number(round, flow, next[flow]) {
        return Err(format!(
            "unexpected message {value} in round {round}, next={next:?}"
        ));
    }
    next[flow] += 1;
    Ok(())
}

fn source(flow: usize) -> String {
    format!("direct-source-{flow}")
}

fn config(name: &str, bind: Option<SocketAddr>) -> RemoteConfig {
    let cfg = RemoteConfig::tcp(name, bind);
    let Some(dir) = std::env::var_os("PARROT_DIRECT_TLS") else {
        return cfg;
    };
    let dir = std::path::PathBuf::from(dir);
    cfg.with_mtls(
        parrot_remote::tls::TlsConfig {
            cert_pem: std::fs::read(dir.join(format!("{name}.pem"))).unwrap(),
            key_pem: std::fs::read(dir.join(format!("{name}.key"))).unwrap(),
            ca_pem: std::fs::read(dir.join("ca.pem")).unwrap(),
        },
        [],
    )
}

fn check_wire(mut events: parrot_remote::capture::CaptureReceiver, ordered: bool) {
    use parrot_remote::{
        capture::CaptureDirection,
        frame::{flags, frame_type},
    };
    let mut peers = std::collections::BTreeSet::new();
    while let Some(event) = events.blocking_recv() {
        if event.direction != CaptureDirection::Rx
            || event.frame.header.frame_type != frame_type::TELL
        {
            continue;
        }
        let is_ordered = matches!(
            event.frame.type_key.as_str(),
            parrot_remote::ordered::DATA_KEY | parrot_remote::ordered::ADMIT_KEY
        );
        assert_eq!(is_ordered, ordered);
        if !ordered {
            assert_ne!(event.frame.header.flags & flags::TELL_WINDOW, 0);
        }
        peers.insert(event.wire.peer_node.clone().unwrap());
    }
    assert_eq!(peers, (0..SOURCES).map(source).collect());
    println!(
        "DIRECT_WIRE {}",
        serde_json::json!({"ordered":ordered,"peers":peers})
    );
}

async fn receiver(bind: Option<SocketAddr>, sources: &[SocketAddr]) {
    use parrot_remote::capture::{CaptureLimits, FrameCapture};
    let (sink, mut rx) = mpsc::channel(1);
    let mut cfg = config(DEST, bind);
    let ordered = std::env::var_os("PARROT_DIRECT_TLS").is_some();
    let profile = std::env::var("PARROT_DIRECT_BUDGET").unwrap_or_else(|_| "default".into());
    let mut knobs = cfg.knobs.unwrap_or_default();
    match profile.as_str() {
        "default" => {}
        "single-window" | "shared-frame" if !ordered => {
            knobs.inbound_dispatch_per_connection = 2; // Advertises a one-frame window.
            if profile == "shared-frame" {
                knobs.reorder_frame_capacity = 1;
            }
        }
        _ => panic!("unsupported direct receiver budget {profile} for ordered={ordered}"),
    }
    cfg.knobs = Some(knobs);
    println!(
        "DIRECT_BUDGET {}",
        serde_json::json!({
            "profile":profile, "dispatch_per_connection":knobs.inbound_dispatch_per_connection,
            "reorder_frames":knobs.reorder_frame_capacity, "reorder_bytes":knobs.reorder_byte_capacity,
        })
    );
    let (capture, events) = FrameCapture::channel(CaptureLimits::default()).unwrap();
    cfg.capture = Some(capture.clone());
    let mut check = Some(tokio::task::spawn_blocking(move || {
        check_wire(events, ordered)
    }));
    let node = RemoteActorSystem::new(cfg, Arc::new(EchoStub(sink))).unwrap();
    node.start().await.unwrap();
    if let Some(address) = node.local_addr() {
        println!("DIRECT_READY {address}");
    }
    for (flow, address) in sources.iter().enumerate() {
        node.connect(&NodeAddr::tcp(source(flow), *address))
            .await
            .unwrap();
    }
    for round in 0..ROUNDS {
        let mut next = [0; SOURCES];
        if round == 0 {
            while rx.is_empty() {
                tokio::task::yield_now().await;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        for _ in 0..SOURCES * TELL_BATCH {
            record(round, &mut next, rx.recv().await.unwrap()).unwrap();
        }
        assert_eq!(next, [TELL_BATCH; SOURCES]);
        if let Some(check) = check.take() {
            capture.close();
            check.await.unwrap();
        }
        let mut peers: Vec<_> = node
            .links_snapshot()
            .await
            .into_iter()
            .map(|(id, _, _)| id)
            .collect();
        peers.sort_unstable();
        assert_eq!(peers, (0..SOURCES).map(source).collect::<Vec<_>>());
        println!(
            "DIRECT_RECEIVED {}",
            serde_json::json!({"round":round,"per_source":next,"peers":peers})
        );
        node.remote_ref(&format!("parrot://{}/user/echo", source(0)))
            .unwrap()
            .deliver(Box::new(BenchPing(round as u64)))
            .await
            .unwrap();
    }
    let mut finished = [false; SOURCES];
    for _ in 0..SOURCES {
        let value = rx.recv().await.unwrap();
        let flow = usize::try_from(value.checked_sub(FINISH).unwrap()).unwrap();
        assert!(!std::mem::replace(&mut finished[flow], true));
    }
    node.remote_ref(&format!("parrot://{}/user/echo", source(0)))
        .unwrap()
        .deliver(Box::new(BenchPing(FINISH)))
        .await
        .unwrap();
    while !node.links_snapshot().await.is_empty() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    node.shutdown().await.unwrap();
    assert!(rx.try_recv().is_err(), "extra receiver delivery");
}

async fn sender(address: SocketAddr, listen: bool) {
    let (receipts, mut rx) = mpsc::channel(1);
    let mut nodes = Vec::new();
    for flow in 0..SOURCES {
        let lookup: Arc<dyn LocalLookup> = if flow == 0 {
            Arc::new(EchoStub(receipts.clone()))
        } else {
            Arc::new(ClientLookup)
        };
        let node = RemoteActorSystem::new(config(&source(flow), listen.then_some(address)), lookup)
            .unwrap();
        node.start().await.unwrap();
        if !listen {
            node.connect(&NodeAddr::tcp(DEST, address)).await.unwrap();
        }
        nodes.push(node);
    }
    if listen {
        let addresses: Vec<_> = nodes
            .iter()
            .map(|node| node.local_addr().unwrap().to_string())
            .collect();
        println!("DIRECT_READY {}", addresses.join(","));
        for node in &nodes {
            while !node
                .links_snapshot()
                .await
                .iter()
                .any(|(peer, _, _)| peer == DEST)
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
    }
    let targets: Vec<RemoteActorRef> = nodes
        .iter()
        .map(|node| {
            node.remote_ref(&format!("parrot://{DEST}/user/echo"))
                .unwrap()
        })
        .collect();
    for round in 0..ROUNDS {
        let started = Instant::now();
        let mut tasks = tokio::task::JoinSet::new();
        for (flow, target) in targets.iter().cloned().enumerate() {
            tasks.spawn(async move {
                let mut times = Vec::with_capacity(TELL_BATCH);
                for offset in 0..TELL_BATCH {
                    let t = Instant::now();
                    target
                        .deliver(Box::new(BenchPing(number(round, flow, offset))))
                        .await
                        .unwrap();
                    times.push(t.elapsed().as_nanos() as u64);
                }
                (flow, times, started.elapsed().as_nanos() as u64)
            });
        }
        let mut flows = Vec::with_capacity(SOURCES);
        while let Some(result) = tasks.join_next().await {
            flows.push(result.unwrap());
        }
        assert_eq!(rx.recv().await, Some(round as u64));
        let duration = started.elapsed().as_nanos() as u64;
        let mut send_p99 = [0; SOURCES];
        let mut last_send = [0; SOURCES];
        let mut times = Vec::with_capacity(TELL_BATCH * SOURCES);
        for (flow, mut samples, finished) in flows {
            samples.sort_unstable();
            send_p99[flow] = samples[(samples.len() * 99).div_ceil(100) - 1];
            last_send[flow] = finished;
            times.extend(samples);
        }
        times.sort_unstable();
        let n = times.len();
        println!(
            "DIRECT_TRIAL {}",
            serde_json::json!({"round":round,"messages":n,
            "verified_ns":duration,"send_p50_ns":times[n.div_ceil(2)-1],
            "send_p99_ns":times[(n*99).div_ceil(100)-1],
            "source_send_p99_ns":send_p99,"source_last_send_ns":last_send})
        );
    }
    for (flow, target) in targets.iter().enumerate() {
        target
            .deliver(Box::new(BenchPing(FINISH + flow as u64)))
            .await
            .unwrap();
    }
    assert_eq!(rx.recv().await, Some(FINISH));
    for node in nodes {
        node.shutdown().await.unwrap();
    }
    assert!(rx.try_recv().is_err(), "extra receipt");
}

#[test]
fn observe_each_source_order_even_when_totals_match() {
    let mut next = [0; SOURCES];
    record(1, &mut next, number(1, 2, 0)).unwrap();
    for (round, flow, offset) in [(1, 2, 0), (1, 2, 2), (0, 3, 0), (2, 1, 0)] {
        assert!(record(1, &mut next, number(round, flow, offset)).is_err());
    }
    assert_eq!(next, [0, 0, 1, 0]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "run both hosts with PARROT_DIRECT_ROLE and PARROT_DIRECT_ADDR"]
async fn direct_tcp() {
    let address = std::env::var("PARROT_DIRECT_ADDR").unwrap();
    tokio::time::timeout(Duration::from_secs(120), async {
        match std::env::var("PARROT_DIRECT_ROLE").as_deref() {
            Ok("receiver") => receiver(Some(address.parse().unwrap()), &[]).await,
            Ok("sender") => sender(address.parse().unwrap(), false).await,
            Ok("listening-sender") => sender(address.parse().unwrap(), true).await,
            Ok("dialing-receiver") => {
                let peers: Vec<_> = address
                    .split(',')
                    .map(|addr| addr.parse().unwrap())
                    .collect();
                assert_eq!(peers.len(), SOURCES);
                receiver(None, &peers).await;
            }
            _ => panic!("unknown PARROT_DIRECT_ROLE"),
        }
    })
    .await
    .expect("direct cross-host trial timed out");
}
