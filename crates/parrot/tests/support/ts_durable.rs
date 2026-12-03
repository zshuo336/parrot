// SPDX-License-Identifier: AGPL-3.0-only
use parrot_api::address::ActorRef;
use parrot_remote::{
    bytes::Bytes,
    durable::{
        DurableEnvelope, DurableReceiver, InboxError, InboxHandle, InboxLimits, TransactionalInbox,
    },
    tls::TlsConfig,
    LocalLookup, RemoteActorSystem, RemoteConfig,
};
use std::{fs, path::Path, sync::Arc, time::Duration};
use tokio::process::Command;

const PATH: &str = "/user/counter";
struct Counter {
    inbox: InboxHandle,
    exit_after_commit: bool,
}

#[async_trait::async_trait]
impl DurableReceiver for Counter {
    async fn receive(&self, message: DurableEnvelope) -> Result<(), InboxError> {
        self.inbox.receive(message).await?;
        if self.exit_after_commit {
            // The real inbox committed, but ingress has not constructed the receipt.
            std::process::exit(86);
        }
        Ok(())
    }
}

struct Lookup(Arc<Counter>);
#[async_trait::async_trait]
impl LocalLookup for Lookup {
    async fn lookup(&self, _: &str) -> Option<Box<dyn ActorRef>> {
        None
    }
    fn durable_receiver(&self, path: &str) -> Option<Arc<dyn DurableReceiver>> {
        (path == PATH).then(|| self.0.clone() as Arc<dyn DurableReceiver>)
    }
}

async fn open(dir: &Path) -> TransactionalInbox {
    TransactionalInbox::open(
        dir.join("inbox"),
        "rust.test",
        PATH,
        Bytes::from_static(&[0]),
        InboxLimits::default(),
        |state, message| {
            if message.type_key != "counter:add" || message.payload.len() != 1 {
                return Err("invalid counter message".into());
            }
            Ok(Bytes::from(vec![state[0]
                .checked_add(message.payload[0])
                .ok_or("counter overflow")?]))
        },
    )
    .await
    .unwrap()
}

pub(super) async fn peer(dir: &Path) {
    let inbox = open(dir).await;
    let tls = TlsConfig {
        cert_pem: fs::read(dir.join("cert")).unwrap(),
        key_pem: fs::read(dir.join("key")).unwrap(),
        ca_pem: fs::read(dir.join("ca")).unwrap(),
    };
    let mut config =
        RemoteConfig::tcp("rust.test", Some("127.0.0.1:0".parse().unwrap())).with_mtls(tls, []);
    config.extra_caps = parrot_remote::handshake::caps::PB;
    let exit_after_commit = std::env::var_os("PARROT_TS_TEST_EXIT_AFTER_COMMIT").is_some();
    let handle = inbox.handle();
    // On recovery, inspect persisted state before admitting any network request.
    assert_eq!(
        handle.snapshot().state.as_ref(),
        &[if exit_after_commit { 0 } else { 7 }]
    );
    let server = RemoteActorSystem::new(
        config,
        Arc::new(Lookup(Arc::new(Counter {
            inbox: handle,
            exit_after_commit,
        }))),
    )
    .unwrap();
    server.start().await.unwrap();
    fs::write(
        dir.join("port.tmp"),
        server.local_addr().unwrap().port().to_string(),
    )
    .unwrap();
    fs::rename(dir.join("port.tmp"), dir.join("port")).unwrap();
    std::future::pending::<()>().await;
}

pub(super) async fn restart(source: &Path, build: &Path) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let creds =
        super::tls_test_nodes(&[("rust.test", "rust.test"), ("reader.test", "reader.test")]);
    for (name, bytes) in [
        ("ca", &creds[0].ca_pem),
        ("cert", &creds[0].cert_pem),
        ("key", &creds[0].key_pem),
        ("client-cert", &creds[1].cert_pem),
        ("client-key", &creds[1].key_pem),
    ] {
        fs::write(path.join(name), bytes).unwrap();
    }
    tokio::time::timeout(Duration::from_secs(40), async {
        for phase in ["commit", "retry"] {
            let mut command = Command::new(std::env::current_exe().unwrap());
            command.args(["--exact", "lite_handshake_negotiation_with_rust", "--nocapture"])
                .env("PARROT_TS_DURABLE_TEST_PEER", path).env_remove("PARROT_TS_TEST_EXIT_AFTER_COMMIT").kill_on_drop(true);
            if phase == "commit" { command.env("PARROT_TS_TEST_EXIT_AFTER_COMMIT","1"); }
            let mut server = command.spawn().unwrap();
            while !path.join("port").is_file() {
                assert!(server.try_wait().unwrap().is_none(), "receiver exited before readiness");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let status = Command::new("node").arg(source.join("tests/durable_with_rust.mjs"))
                .arg(build).arg(path).arg(phase).kill_on_drop(true).status().await.unwrap();
            assert!(status.success(), "TypeScript {phase} failed");
            if phase == "commit" { assert_eq!(server.wait().await.unwrap().code(), Some(86)); }
            else { server.kill().await.unwrap(); }
            fs::remove_file(path.join("port")).unwrap();
        }
        let mut inbox = open(path).await;
        assert_eq!(inbox.handle().snapshot().state.as_ref(), &[10], "duplicate or lost business effect");
        inbox.close().await.unwrap();
        println!("LITE-DURABLE PASS counter 0 -> 7 before lost receipt -> 10 after restart, retry and next message");
    }).await.expect("TypeScript durable restart deadline");
}
