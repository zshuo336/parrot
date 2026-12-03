// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

struct Ledger {
    gates: PathBuf,
    entries: Arc<Mutex<Vec<u8>>>,
    full_rounds: Arc<Mutex<[u32; 8]>>,
    hold_first_full: bool,
}

async fn wait_for_release(dir: &Path, gate: &str) {
    std::fs::write(dir.join(format!("entered-{gate}")), []).unwrap();
    let release = dir.join(format!("release-{gate}"));
    tokio::time::timeout(Duration::from_secs(10), async {
        while !release.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("sender must release ledger");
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
            let bytes = &msg.downcast_ref::<LiteEcho>().unwrap().0;
            let &[value] = bytes.as_slice() else {
                assert_eq!(
                    bytes.len(),
                    (1 << 20) - 28 - "/user/ledger".len() - "bin:u:Echo".len()
                );
                let round = u32::from_le_bytes(bytes[..4].try_into().unwrap());
                let lane = usize::from(bytes[4]);
                assert!(lane < 8 && bytes[5..].iter().all(|&byte| usize::from(byte) == lane + 1));
                if self.hold_first_full {
                    self.hold_first_full = false;
                    wait_for_release(&self.gates, "full").await;
                }
                let mut counts = self.full_rounds.lock().unwrap();
                assert_eq!(
                    counts[lane], round,
                    "missing, stale or duplicated full delivery"
                );
                counts[lane] += 1;
                return Ok(Box::new(()) as BoxedMessage);
            };
            if matches!(value, 11 | 3 | 5 | 9) {
                wait_for_release(&self.gates, &value.to_string()).await;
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
    outbound_ledger("python.test").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires built JVM gateway; run make test-jvm-delivery"]
async fn jvm_sender_waits_for_rust_handler() {
    outbound_ledger("jvm.test").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Erlang OTP 27+; run make test-erl-delivery"]
async fn erlang_sender_waits_for_rust_handler() {
    outbound_ledger("erlang.test").await;
}

async fn outbound_ledger(peer: &str) {
    let dir = tempfile::tempdir().unwrap();
    let entries = Arc::new(Mutex::new(Vec::new()));
    let full_rounds = Arc::new(Mutex::new([0; 8]));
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
                full_rounds: full_rounds.clone(),
                hold_first_full: peer == "jvm.test",
            },
            "/user/ledger",
            None,
            ThreadActorConfig::default(),
        )
        .await
        .unwrap();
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
    let mut command = if peer == "jvm.test" {
        let mut cmd = tokio::process::Command::new("java");
        cmd.arg("-cp")
            .arg(std::env::var_os("PARROT_JVM_CP").expect("JVM test classpath"))
            .arg("parrot.protocol.jvm.RustDeliverySender");
        cmd
    } else if peer == "erlang.test" {
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../interop/erlang");
        let compiled = tokio::process::Command::new("erlc")
            .current_dir(&source)
            .arg("-Werror")
            .arg("-o")
            .arg(dir.path())
            .args([
                "parrot_gw.erl",
                "parrot_trace.erl",
                "parrot_tls_crl.erl",
                "parrot_delivery.erl",
                "tests/test_delivery_sender.erl",
            ])
            .kill_on_drop(true)
            .output()
            .await
            .unwrap();
        assert!(
            compiled.status.success(),
            "{}{}",
            String::from_utf8_lossy(&compiled.stdout),
            String::from_utf8_lossy(&compiled.stderr)
        );
        let mut cmd = tokio::process::Command::new("erl");
        cmd.args(["-noshell", "-pa"])
            .arg(dir.path())
            .args(["-s", "test_delivery_sender", "run", "-extra"])
            .env("PARROT_SECURITY_MODE", "mtls")
            .env("PARROT_NODE_ID", peer)
            .env("PARROT_TLS_CA", dir.path().join("ca.pem"))
            .env("PARROT_TLS_CERT", dir.path().join("cert.pem"))
            .env("PARROT_TLS_KEY", dir.path().join("key.pem"))
            .env("ERL_CRASH_DUMP", dir.path().join("crash.dump"));
        cmd
    } else {
        let python = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../interop/python");
        let mut cmd = tokio::process::Command::new("python3");
        cmd.arg(python.join("tests/run_outbound_completion.py"))
            .env("PYTHONPATH", python);
        cmd
    };
    let language = peer.trim_end_matches(".test").to_ascii_uppercase();
    let full = matches!(peer, "python.test" | "jvm.test");
    let seconds: u64 = if full {
        std::env::var(format!("PARROT_{language}_FULL_SECONDS"))
            .unwrap_or_else(|_| "0".into())
            .parse()
            .unwrap()
    } else {
        0
    };
    assert!(seconds <= 3600);
    let result = tokio::time::timeout(
        Duration::from_secs(35 + seconds),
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
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let expected: &[u8] = if peer == "erlang.test" {
        &[7, 11, 3, 5, 2, 9, 4]
    } else {
        &[7, 11, 3, 5, 2]
    };
    assert_eq!(entries.lock().unwrap().as_slice(), expected);
    if full {
        let stdout = String::from_utf8(output.stdout).unwrap();
        let prefix = format!("{language}-FULL-PASS ");
        let line = stdout
            .lines()
            .find_map(|s| s.strip_prefix(&prefix))
            .unwrap();
        let report: serde_json::Value = serde_json::from_str(line).unwrap();
        let rounds = u32::try_from(report["rounds"].as_u64().unwrap()).unwrap();
        assert!(rounds >= 2);
        assert_eq!(*full_rounds.lock().unwrap(), [rounds; 8]);
        print!("{stdout}");
        println!("RUST-FULL-LEDGER {:?}", *full_rounds.lock().unwrap());
    }
    println!("{language}-SENDER PASS ledger={expected:?}");
}
