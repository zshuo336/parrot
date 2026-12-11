// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use futures::future::join_all;
use parrot_api::{address::ActorRef, errors::ActorError};
use parrot_node::{NGet, NGetTotal, NGot, NInc, NPut, NTotal};
use parrot_remote::{NodeAddr, RemoteActorRef, RemoteActorSystem, RemoteConfig};
use std::sync::Arc;

const WAIT: Duration = Duration::from_secs(10);
const WIDTH: u64 = 16;

#[cfg(target_os = "linux")]
fn sockets(pid: u32) -> usize {
    std::fs::read_dir(format!("/proc/{pid}/fd"))
        .unwrap()
        .filter_map(|fd| std::fs::read_link(fd.unwrap().path()).ok())
        .filter(|target| {
            target
                .as_os_str()
                .as_encoded_bytes()
                .starts_with(b"socket:[")
        })
        .count()
}

#[cfg(target_os = "linux")]
fn sample(pid: u32, phase: &str) {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    let kib = |key: &str| -> u64 {
        let mut fields = status
            .lines()
            .find_map(|line| line.strip_prefix(key))
            .unwrap()
            .split_whitespace();
        let value = fields.next().unwrap().parse().unwrap();
        assert_eq!(fields.next(), Some("kB"));
        value
    };
    let high = kib("VmHWM:");
    let rss = kib("VmRSS:");
    assert!(rss > 0 && high >= rss);
    println!(
        "TENANT_RESOURCES phase={phase} rss_kib={rss} peak_kib={high} sockets={}",
        sockets(pid)
    );
}

async fn wave(counter: &RemoteActorRef, kv: &RemoteActorRef, round: u64) {
    let count = join_all((0..WIDTH).map(|_| async {
        let reply = counter
            .send_with_timeout(Box::new(NInc(1)), Some(WAIT))
            .await
            .unwrap();
        reply.downcast_ref::<NTotal>().unwrap().0
    }));
    let writes = join_all((0..WIDTH).map(|slot| async move {
        let value = format!("{round}:{slot}:{}", "v".repeat(32 * 1024));
        let reply = kv
            .send_with_timeout(Box::new(NPut(slot.to_string(), value.clone())), Some(WAIT))
            .await
            .unwrap();
        assert_eq!(
            reply.downcast_ref::<NGot>().unwrap().0.as_ref(),
            Some(&value)
        );
    }));
    let (mut totals, _) = tokio::join!(count, writes);
    totals.sort_unstable();
    assert_eq!(
        totals,
        (round * WIDTH + 1..=(round + 1) * WIDTH).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn tenant_grants_survive_concurrent_load_and_node_releases_connections() {
    let fixture = Fixture::new();
    let (ca, issuer) = certificate_authority(&fixture);
    node_credentials(&fixture, &ca, &issuer, "tenants.test", 1);
    let file = fixture.config(
        r#"
[remote.node]
node_id = "tenants.test"
[remote.transport]
connection_capacity = 2
inbound_ask_capacity = 32
inbound_ask_per_source = 16
[remote.security]
mode = "mtls"
cert_path = "tenants.test.crt"
key_path = "tenants.test.key"
ca_path = "ca.pem"
[remote.security.actor_acl]
"/user/counter" = ["alpha.test", "alpha-next.test"]
"/user/kv" = ["beta.test"]
"#,
    );
    let mut child = fixture
        .command()
        .env("PARROT_CONFIG", file)
        .env("PARROT_ACTORS", "counter,kv")
        .spawn()
        .unwrap();
    let endpoint = exited_or_ready(&mut child).await.unwrap().parse().unwrap();
    let address = NodeAddr::tcp("tenants.test", endpoint);
    let pid = child.id().unwrap();
    #[cfg(target_os = "linux")]
    let baseline = {
        sample(pid, "ready");
        sockets(pid)
    };

    let client = |name: &str, serial| {
        RemoteActorSystem::new(
            RemoteConfig::tcp(name, None)
                .with_mtls(node_credentials(&fixture, &ca, &issuer, name, serial), []),
            Arc::new(EmptyLookup),
        )
        .unwrap()
    };
    let alpha = client("alpha.test", 2);
    let beta = client("beta.test", 3);
    let replacement = client("alpha-next.test", 4);
    for peer in [&alpha, &beta, &replacement] {
        peer.start().await.unwrap();
    }
    alpha.connect(&address).await.unwrap();
    beta.connect(&address).await.unwrap();
    assert!(tokio::time::timeout(WAIT, replacement.connect(&address))
        .await
        .unwrap()
        .is_err());
    let count_path = "parrot://tenants.test/user/counter";
    let kv_path = "parrot://tenants.test/user/kv";
    let wrong_store = alpha.remote_ref(kv_path).unwrap();
    let wrong_counter = beta.remote_ref(count_path).unwrap();
    let (a, b) = tokio::join!(
        wrong_store.deliver_with_ack(Box::new(NPut("foreign".into(), "x".into())), WAIT),
        wrong_counter.deliver_with_ack(Box::new(NInc(9999)), WAIT)
    );
    for denied in [a, b] {
        assert!(
            matches!(denied, Err(ActorError::MessageHandlingError(s)) if s == "forbidden: actor access denied")
        );
    }
    let kv = beta.remote_ref(kv_path).unwrap();
    let counter = alpha.remote_ref(count_path).unwrap();
    for round in 0..8 {
        wave(&counter, &kv, round).await;
    }
    let get = |key: &str| kv.send_with_timeout(Box::new(NGet(key.into())), Some(WAIT));
    assert!(get("foreign")
        .await
        .unwrap()
        .downcast_ref::<NGot>()
        .unwrap()
        .0
        .is_none());
    for slot in 0..WIDTH {
        let value = format!("7:{slot}:{}", "v".repeat(32 * 1024));
        assert_eq!(
            get(&slot.to_string())
                .await
                .unwrap()
                .downcast_ref::<NGot>()
                .unwrap()
                .0
                .as_ref(),
            Some(&value)
        );
    }
    #[cfg(target_os = "linux")]
    {
        assert_eq!(sockets(pid), baseline + 2);
        sample(pid, "loaded");
    }
    alpha.shutdown().await.unwrap();
    beta.shutdown().await.unwrap();
    #[cfg(target_os = "linux")]
    {
        tokio::time::timeout(WAIT, async {
            while sockets(pid) != baseline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("server retained tenant sockets");
        sample(pid, "drained");
    }
    tokio::time::timeout(WAIT, async {
        while replacement.connect(&address).await.is_err() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let total = replacement
        .remote_ref(count_path)
        .unwrap()
        .send_with_timeout(Box::new(NGetTotal), Some(WAIT))
        .await
        .unwrap();
    assert_eq!(total.downcast_ref::<NTotal>().unwrap().0, 8 * WIDTH);
    // Terminate the server with an authenticated connection still open.
    assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGTERM) }, 0);
    assert!(finish(&mut child).await.success());
    tokio::time::timeout(WAIT, async {
        while !replacement.links_snapshot().await.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("client retained the stopped node");
    let _rebound = tokio::net::TcpListener::bind(endpoint).await.unwrap();
    replacement.shutdown().await.unwrap();
}
