// SPDX-License-Identifier: AGPL-3.0-only
use super::gateway_mtls::Client;
use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use parrot_remote::frame::{frame_type, Frame, BODY_FIXED_OVERHEAD};
use std::time::Instant;

async fn worker_counts(reader: &mut Client) -> (u32, [u32; 8]) {
    reader
        .send(Frame::ask(
            900,
            "/user/state",
            "full-stats",
            Bytes::new(),
            None,
        ))
        .await
        .unwrap();
    let reply = reader.next().await.unwrap().unwrap();
    assert_eq!(reply.header.frame_type, frame_type::REPLY);
    assert_eq!(reply.header.correlation_id, 900);
    assert_eq!(reply.type_key, "full-stats");
    serde_json::from_slice(&reply.payload).unwrap()
}

#[cfg(target_os = "linux")]
fn rss_kib(pid: u32) -> u64 {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    status
        .lines()
        .find_map(|s| s.strip_prefix("VmRSS:"))
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap()
}

pub async fn exercise(language: &str, reader: &mut Client, gateway_pid: u32, seconds: u64) {
    let (worker_pid, initial) = worker_counts(reader).await;
    assert_ne!(worker_pid, gateway_pid);
    assert_eq!(initial, [0; 8]);
    let path = "/user/state";
    let size = (1 << 20) - BODY_FIXED_OVERHEAD - path.len() - "full".len() - 4;
    let mut values: Vec<_> = (0u8..8)
        .map(|lane| {
            let mut value = vec![lane + 1; size];
            value[4] = lane;
            value
        })
        .collect();
    let start = Instant::now();
    let mut rounds: u32 = 0;
    let mut next_sample = 0;
    loop {
        let base = 1000 + u64::from(rounds) * 8;
        for (lane, value) in values.iter_mut().enumerate() {
            value[..4].copy_from_slice(&rounds.to_le_bytes());
            reader
                .send(Frame::ask(
                    base + lane as u64,
                    path,
                    "full",
                    Bytes::copy_from_slice(value),
                    None,
                ))
                .await
                .unwrap();
        }
        let mut seen = [false; 8];
        for _ in 0..8 {
            let reply = reader.next().await.unwrap().unwrap();
            assert_eq!(
                reply.header.frame_type,
                frame_type::REPLY,
                "unexpected reply type: {}",
                reply.type_key
            );
            assert_eq!(reply.type_key, "full");
            let lane =
                usize::try_from(reply.header.correlation_id.checked_sub(base).unwrap()).unwrap();
            assert!(
                lane < 8 && !seen[lane] && reply.payload.as_ref() == values[lane],
                "incorrect full reply"
            );
            seen[lane] = true;
        }
        rounds += 1;
        let elapsed = start.elapsed();
        let finished = rounds >= 2 && elapsed.as_secs() >= seconds;
        if elapsed.as_secs() >= next_sample || finished {
            #[cfg(target_os = "linux")]
            println!("{language}-FULL-SAMPLE rounds={rounds} elapsed_ms={} rust_kib={} gateway_kib={} worker_kib={}",
                     elapsed.as_millis(), rss_kib(std::process::id()), rss_kib(gateway_pid), rss_kib(worker_pid));
            next_sample = elapsed.as_secs() + 5;
        }
        if finished {
            let (pid, counts) = worker_counts(reader).await;
            assert_eq!(pid, worker_pid);
            assert_eq!(counts, [rounds; 8]);
            println!("{language}-FULL-PASS rounds={rounds} replies={} payload_bytes={size} elapsed_ms={} worker={worker_pid} gateway={gateway_pid} counts={counts:?}", u64::from(rounds)*8, elapsed.as_millis());
            break;
        }
    }
}
