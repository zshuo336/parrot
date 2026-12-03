// SPDX-License-Identifier: AGPL-3.0-only
use parrot_api::address::ActorRef;
use parrot_remote::{
    LocalLookup, RemoteActorSystem, RemoteConfig,
    durable::{DurableOutbox, OutboxConfig},
};
use std::{path::Path, sync::Arc, time::Duration};
use tokio::process::Command;

struct NoActors;
#[async_trait::async_trait]
impl LocalLookup for NoActors {
    async fn lookup(&self, _: &str) -> Option<Box<dyn ActorRef>> {
        None
    }
}

pub(super) async fn restart(source: &Path, build: &Path) {
    let dir = tempfile::tempdir().unwrap();
    let mut creds =
        super::tls_test_nodes(&[("rust.test", "rust.test"), ("ts.test", "ts.test")]).into_iter();
    let mut cfg = RemoteConfig::tcp("rust.test", Some("127.0.0.1:0".parse().unwrap()))
        .with_mtls(creds.next().unwrap(), []);
    cfg.extra_caps = parrot_remote::handshake::caps::PB;
    let system = RemoteActorSystem::new(cfg, Arc::new(NoActors)).unwrap();
    system.start().await.unwrap();
    let client = creds.next().unwrap();
    let tls = serde_json::json!({
        "cert":String::from_utf8(client.cert_pem).unwrap(), "key":String::from_utf8(client.key_pem).unwrap(),
        "ca":String::from_utf8(client.ca_pem).unwrap(), "serverName":"rust.test",
    });
    std::fs::write(
        dir.path().join("tls.json"),
        serde_json::to_vec(&tls).unwrap(),
    )
    .unwrap();
    let port = system.local_addr().unwrap().port().to_string();
    let launch = |phase: &str| {
        Command::new("node")
            .arg(source.join("tests/sqlite_with_rust.mjs"))
            .arg(build)
            .arg(dir.path())
            .arg(&port)
            .arg(phase)
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    };
    // Hold the fallback port without listening for Parrot handshakes. The Node client connects inbound.
    let fallback = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let peer = format!("tcp://ts.test@{}", fallback.local_addr().unwrap())
        .parse()
        .unwrap();
    let mut first = launch("commit");
    while !dir.path().join("ready").exists() {
        assert!(
            first.try_wait().unwrap().is_none(),
            "Node exited before its first handshake"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let mut outbox = DurableOutbox::open(
        dir.path().join("wal"),
        &system,
        peer,
        "/counter",
        "ledger",
        OutboxConfig {
            transactional: true,
            retry_min: Duration::from_millis(30),
            retry_max: Duration::from_millis(100),
            attempt_timeout: Duration::from_millis(500),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let handle = outbox.handle();
    assert_eq!(handle.enqueue("counter:add", &[7]).await.unwrap(), 1);
    assert_eq!(first.wait().await.unwrap().code(), Some(86));
    assert_eq!(handle.status().last_acked, 0);
    let mut second = launch("recover");
    handle.wait_acked(1).await.unwrap();
    assert_eq!(handle.enqueue("counter:add", &[3]).await.unwrap(), 2);
    handle.wait_acked(2).await.unwrap();
    second.kill().await.unwrap();
    assert!(launch("verify").wait().await.unwrap().success());
    outbox.close().await.unwrap();
    system.shutdown().await.unwrap();
    println!("SQLITE-INBOX PASS lost receipt at 7, Rust ack watermark 0 -> 2, final state 10");
}
