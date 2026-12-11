// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_remote::frame::BODY_FIXED_OVERHEAD;
use std::time::Instant;

const PATH: &str = "/user/state";
const KEY: &str = "bin:full";
const LANES: usize = 8;

async fn counts<S: AsyncRead + AsyncWrite + Unpin>(
    client: &mut RawClient<S>,
    cid: u64,
) -> [u32; LANES] {
    client
        .send(Frame::ask(cid, PATH, "bin:counts", Bytes::new(), None))
        .await
        .unwrap();
    let reply = client.next_frame(Duration::from_secs(10)).await.unwrap();
    assert_eq!(reply.header.frame_type, frame_type::REPLY);
    assert_eq!(reply.header.correlation_id, cid);
    assert_eq!(reply.type_key, "bin:counts");
    assert_eq!(reply.payload.len(), 4 * LANES);
    std::array::from_fn(|i| u32::from_le_bytes(reply.payload[4 * i..4 * i + 4].try_into().unwrap()))
}

#[cfg(target_os = "linux")]
fn rss_kib(pid: u32) -> u64 {
    std::fs::read_to_string(format!("/proc/{pid}/status"))
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap()
}

#[tokio::test]
#[ignore = "requires Java 21 and a built gateway; run make test-jvm-gateway"]
async fn full_frames_reach_deployed_component() {
    let seconds: u64 = std::env::var("PARROT_JVM_INBOUND_SECONDS")
        .unwrap_or_else(|_| "0".into())
        .parse()
        .unwrap();
    assert!(seconds <= 3600);
    let pki = Pki::new();
    let mut child = spawn_owned(&mut pki.gateway_for(120 + seconds)).unwrap();
    let port = wait_for_gateway(&mut child, Duration::from_secs(15))
        .await
        .unwrap();
    let admin_cred = pki.issue("operator.test", "operator.test", None);
    let mut admin = session(port, &admin_cred, "operator.test", TopologyRole::Normal)
        .await
        .unwrap();
    let deploy = admin
        .admin(&AdminCommandV2::DeployComponent {
            req_id: 1,
            component: ComponentDeploy {
                name: "state".into(),
                version: "1".into(),
                artifact: AdminArtifactRef::Jvm {
                    main_class: "parrot.protocol.jvm.RustFullFrameEcho".into(),
                    coords: None,
                    uri: None,
                },
                instances: AdminInstancePolicy::Singleton,
                config: None,
            },
        })
        .await
        .unwrap();
    assert!(
        matches!(deploy, AdminReplyV2::Deployed { .. }),
        "{deploy:?}"
    );
    let reader = pki.issue("reader.test", "reader.test", None);
    let frame_limit = 1 << 20;
    let mut client = session_with_hello(
        port,
        &reader,
        HandshakeBody {
            node_id: "reader.test".into(),
            max_frame_len: frame_limit,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(counts(&mut client, 1).await, [0; LANES]);
    let size = frame_limit as usize - BODY_FIXED_OVERHEAD - PATH.len() - KEY.len() - 4;
    let mut values: Vec<_> = (0..LANES as u8)
        .map(|lane| {
            let mut value = vec![lane + 1; size];
            value[4] = lane;
            value
        })
        .collect();
    let start = Instant::now();
    let mut rounds = 0u32;
    let mut next_sample = 0;
    loop {
        let base = 2 + u64::from(rounds) * LANES as u64;
        for (lane, value) in values.iter_mut().enumerate() {
            value[..4].copy_from_slice(&rounds.to_le_bytes());
            client
                .send(Frame::ask(
                    base + lane as u64,
                    PATH,
                    KEY,
                    Bytes::copy_from_slice(value),
                    None,
                ))
                .await
                .unwrap();
        }
        let mut seen = [false; LANES];
        for _ in 0..LANES {
            let reply = client.next_frame(Duration::from_secs(10)).await.unwrap();
            assert_eq!(
                reply.header.frame_type,
                frame_type::REPLY,
                "unexpected frame type for cid {}",
                reply.header.correlation_id
            );
            assert_eq!(reply.type_key, KEY);
            let lane =
                usize::try_from(reply.header.correlation_id.checked_sub(base).unwrap()).unwrap();
            assert!(lane < LANES && !seen[lane], "unexpected reply id");
            assert!(
                reply.payload.as_ref() == values[lane],
                "incorrect bytes for lane {lane}"
            );
            seen[lane] = true;
        }
        rounds += 1;
        let elapsed = start.elapsed();
        let finished = rounds >= 2 && elapsed.as_secs() >= seconds;
        if elapsed.as_secs() >= next_sample || finished {
            #[cfg(target_os = "linux")]
            println!(
                "JVM-INBOUND-SAMPLE rounds={rounds} elapsed_ms={} rust_rss_kib={} jvm_rss_kib={}",
                elapsed.as_millis(),
                rss_kib(std::process::id()),
                rss_kib(child.id().unwrap())
            );
            next_sample = elapsed.as_secs() + 5;
        }
        if finished {
            let observed = counts(&mut client, base + LANES as u64).await;
            assert_eq!(observed, [rounds; LANES]);
            println!("JVM-INBOUND-PASS rounds={rounds} replies={} payload_bytes={size} elapsed_ms={} counts={observed:?}", u64::from(rounds)*LANES as u64, elapsed.as_millis());
            break;
        }
    }
    child.kill().await.unwrap();
}
