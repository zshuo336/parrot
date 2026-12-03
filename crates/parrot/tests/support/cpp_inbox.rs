// SPDX-License-Identifier: AGPL-3.0-only
use super::{compile_cpp, cpp_program, lite_tls::tls_test_nodes, python_program, wait_for_file};
use parrot_api::address::ActorRef;
use parrot_remote::{
    LocalLookup, RemoteActorSystem, RemoteConfig,
    durable::{DurableOutbox, OutboxConfig},
    tls::TlsConfig,
};
use std::{fs, net::SocketAddr, path::Path, sync::Arc, time::Duration};
use tokio::net::{TcpListener, TcpStream};

struct NoActors;
#[async_trait::async_trait]
impl LocalLookup for NoActors {
    async fn lookup(&self, _: &str) -> Option<Box<dyn ActorRef>> {
        None
    }
}
async fn sender(node: &str, tls: TlsConfig) -> Arc<RemoteActorSystem> {
    let cfg = RemoteConfig::tcp(node, None).with_mtls(tls, []);
    let system = RemoteActorSystem::new(cfg, Arc::new(NoActors)).unwrap();
    system.start().await.unwrap();
    system
}
async fn outbox(
    directory: &Path,
    system: &Arc<RemoteActorSystem>,
    address: SocketAddr,
    session: &str,
) -> DurableOutbox {
    DurableOutbox::open(
        directory,
        system,
        format!("tcp://cpp.test@{address}").parse().unwrap(),
        "/counter",
        session,
        OutboxConfig {
            transactional: true,
            retry_min: Duration::from_millis(50),
            retry_max: Duration::from_millis(100),
            ..Default::default()
        },
    )
    .await
    .unwrap()
}
async fn require_rejection(box_: &DurableOutbox, value: u8, expected: &str) {
    let handle = box_.handle();
    handle.enqueue("counter:add", &[value]).await.unwrap();
    loop {
        let status = handle.status();
        if let Some(error) = status.last_error {
            assert!(error.contains(expected), "expected {expected}, got {error}");
            assert_eq!(status.last_acked, 0);
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
fn address(root: &Path) -> SocketAddr {
    format!(
        "127.0.0.1:{}",
        fs::read_to_string(root.join("port")).unwrap()
    )
    .parse()
    .unwrap()
}

#[tokio::test]
async fn cpp_inbox_keeps_business_state_and_sequence_after_lost_receipt() {
    inbox_recovery(false).await;
}

#[tokio::test]
async fn python_inbox_keeps_business_state_and_sequence_after_lost_receipt() {
    inbox_recovery(true).await;
}

async fn inbox_recovery(python: bool) {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let binary = root.join("receiver");
    if !python {
        compile_cpp("test_durable_inbox.cpp", &binary).await;
    }
    let [receiver, trusted, guest]: [TlsConfig; 3] = tls_test_nodes(&[
        ("cpp.test", "cpp.test"),
        ("rust.test", "rust.test"),
        ("guest.test", "guest.test"),
    ])
    .try_into()
    .ok()
    .unwrap();
    let tls = root.join("tls");
    fs::create_dir(&tls).unwrap();
    for (name, bytes) in [
        ("cert.pem", receiver.cert_pem),
        ("key.pem", receiver.key_pem),
        ("ca.pem", receiver.ca_pem),
    ] {
        fs::write(tls.join(name), bytes).unwrap();
    }
    let launch = |phase: &str| {
        let mut command = if python {
            python_program("run_durable_inbox.py")
        } else {
            cpp_program(&binary)
        };
        command
            .arg(root)
            .arg(phase)
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    };
    tokio::time::timeout(Duration::from_secs(45), async {
        let mut first = launch("commit");
        wait_for_file(&mut first, &root.join("port")).await;
        let target = address(root);
        let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let via = proxy.local_addr().unwrap();
        let proxy_task = tokio::spawn(async move {
            let (mut upstream, _) = proxy.accept().await.unwrap();
            let mut downstream = TcpStream::connect(target).await.unwrap();
            tokio::io::copy_bidirectional(&mut upstream, &mut downstream).await
        });
        let trusted = sender("rust.test", trusted).await;
        let wal = root.join("wal");
        let mut first_outbox = outbox(&wal, &trusted, via, "ledger").await;
        assert_eq!(first_outbox.handle().enqueue("counter:add", &[7]).await.unwrap(), 1);
        wait_for_file(&mut first, &root.join("in-handler")).await;
        // Drop both real sockets before allowing the transition to finish.
        proxy_task.abort();
        assert!(proxy_task.await.unwrap_err().is_cancelled());
        fs::write(root.join("disconnected"), []).unwrap();
        assert_eq!(first.wait().await.unwrap().code(), Some(86));
        assert_eq!(first_outbox.handle().status().last_acked, 0);
        first_outbox.close().await.unwrap();
        fs::remove_file(root.join("port")).unwrap();

        let mut second = launch("recover");
        wait_for_file(&mut second, &root.join("port")).await;
        let target = address(root);
        let mut recovered = outbox(&wal, &trusted, target, "ledger").await;
        let handle = recovered.handle();
        handle.wait_acked(1).await.unwrap();
        assert_eq!(handle.enqueue("counter:add", &[3]).await.unwrap(), 2);
        handle.wait_acked(2).await.unwrap();
        assert_eq!(handle.status().last_acked, 2);
        let guest = sender("guest.test", guest).await;
        let mut denied = outbox(&root.join("guest-wal"), &guest, target, "ledger").await;
        require_rejection(&denied, 50, "actor access denied").await;
        denied.close().await.unwrap();
        guest.shutdown().await.unwrap();
        let first_error = if python { "transition failed" } else { "omitted state" };
        for (value, error) in [(1, first_error), (2, "transition failed"), (3, "transition failed"), (4, "transition failed")] {
            let mut rejected = outbox(&root.join(format!("bad-{value}")), &trusted, target, "bad-transition").await;
            require_rejection(&rejected, value, error).await;
            rejected.close().await.unwrap();
        }
        recovered.close().await.unwrap();
        trusted.shutdown().await.unwrap();
        fs::write(root.join("finish"), []).unwrap();
        assert!(second.wait().await.unwrap().success());
        assert!(launch("inspect").wait().await.unwrap().success());
        let language = if python { "PYTHON" } else { "CPP" };
        println!("{language}-INBOX PASS lost receipt at 7, ACK 0 -> 2, reopened state 10 at revision 2, guest and four invalid transitions denied");
    }).await.expect("transactional receiver deadline");
}
