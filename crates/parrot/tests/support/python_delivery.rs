// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

struct Ledger {
    gates: PathBuf,
    entries: Arc<Mutex<Vec<u8>>>,
}

impl Actor for Ledger {
    type Config = EmptyConfig;
    type Context = ThreadContext<Self>;
    fn receive_message<'a>(
        &'a mut self,
        msg: BoxedMessage,
        _: &'a mut Self::Context,
    ) -> BoxedFuture<'a, ActorResult<BoxedMessage>> {
        Box::pin(async move {
            let &[value] = msg.downcast_ref::<LiteEcho>().unwrap().0.as_slice() else {
                panic!("expected one ledger delta");
            };
            if matches!(value, 11 | 3 | 5) {
                std::fs::write(self.gates.join(format!("entered-{value}")), []).unwrap();
                tokio::time::timeout(Duration::from_secs(10), async {
                    while !self.gates.join(format!("release-{value}")).exists() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("sender must release ledger");
            }
            self.entries.lock().unwrap().push(value);
            Ok(Box::new(()) as BoxedMessage)
        })
    }
    fn state(&self) -> parrot_api::actor::ActorState {
        parrot_api::actor::ActorState::Running
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Python TLS extras; run make test-python-delivery"]
async fn python_sender_waits_for_rust_handler() {
    outbound_ledger(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires built JVM gateway; run make test-jvm-delivery"]
async fn jvm_sender_waits_for_rust_handler() {
    outbound_ledger(true).await;
}

async fn outbound_ledger(jvm: bool) {
    let dir = tempfile::tempdir().unwrap();
    let entries = Arc::new(Mutex::new(Vec::new()));
    let facade = Arc::new(
        ParrotActorSystem::new(ActorSystemConfig::default())
            .await
            .unwrap(),
    );
    let engine = ThreadActorSystem::shared(Default::default());
    facade
        .register_thread_system("eng".into(), engine.clone(), true)
        .await
        .unwrap();
    engine
        .spawn_at(
            Ledger {
                gates: dir.path().into(),
                entries: entries.clone(),
            },
            "/user/ledger",
            None,
            ThreadActorConfig::default(),
        )
        .await
        .unwrap();
    let peer = if jvm { "jvm.test" } else { "python.test" };
    let mut nodes = tls_test_nodes(&[("rust.test", "rust.test"), (peer, peer)]).into_iter();
    let mut config = RemoteConfig::tcp("rust.test", Some(([127, 0, 0, 1], 0).into()))
        .with_mtls(nodes.next().unwrap(), []);
    config.actor_acl = Some(parrot_config::actor_acl::ActorAcl(
        [("/user/ledger".into(), [peer.into()].into())].into(),
    ));
    let server = RemoteActorSystem::new(config, Arc::new(Lookup { facade })).unwrap();
    server.start().await.unwrap();
    let cert = nodes.next().unwrap();
    for (name, bytes) in [
        ("ca.pem", cert.ca_pem),
        ("cert.pem", cert.cert_pem),
        ("key.pem", cert.key_pem),
    ] {
        std::fs::write(dir.path().join(name), bytes).unwrap();
    }
    let mut command = if jvm {
        let mut cmd = tokio::process::Command::new("java");
        cmd.arg("-cp")
            .arg(std::env::var_os("PARROT_JVM_CP").expect("JVM test classpath"))
            .arg("parrot.protocol.jvm.RustDeliverySender");
        cmd
    } else {
        let python = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../interop/python");
        let mut cmd = tokio::process::Command::new("python3");
        cmd.arg(python.join("tests/run_outbound_completion.py"))
            .env("PYTHONPATH", python);
        cmd
    };
    let result = tokio::time::timeout(
        Duration::from_secs(35),
        command
            .arg(server.local_addr().unwrap().port().to_string())
            .arg(dir.path())
            .kill_on_drop(true)
            .output(),
    )
    .await;
    server.shutdown().await.unwrap();
    let output = result.expect("client deadline").expect("start sender");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(*entries.lock().unwrap(), [7, 11, 3, 5, 2]);
    let language = if jvm { "JVM" } else { "PYTHON" };
    println!("{language}-SENDER PASS ledger=[7,11,3,5,2]");
}
