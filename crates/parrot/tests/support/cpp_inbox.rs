// SPDX-License-Identifier: AGPL-3.0-only
use super::{
    compile_cpp, compile_erlang, cpp_program, erlang_program, jvm_program, kill_port,
    lite_tls::tls_test_nodes, python_program, wait_for_file,
};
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

#[derive(Clone, Copy)]
enum Receiver {
    Cpp,
    Python,
    Jvm { traced: bool },
    Erlang,
}

#[tokio::test]
async fn cpp_inbox_keeps_business_state_and_sequence_after_lost_receipt() {
    inbox_recovery(Receiver::Cpp, false).await;
}

#[tokio::test]
async fn cpp_inbox_retries_pending_transition_after_rejected_recovery() {
    inbox_recovery(Receiver::Cpp, true).await;
}

#[tokio::test]
async fn python_inbox_keeps_business_state_and_sequence_after_lost_receipt() {
    inbox_recovery(Receiver::Python, false).await;
}

#[tokio::test]
async fn python_inbox_replays_admitted_transaction_before_open_returns() {
    inbox_recovery(Receiver::Python, true).await;
}

#[tokio::test]
#[ignore = "requires built JVM gateway; run make test-jvm-durable"]
async fn jvm_inbox_keeps_business_state_and_sequence_after_lost_receipt() {
    inbox_recovery(Receiver::Jvm { traced: false }, false).await;
}

#[tokio::test]
#[ignore = "requires built JVM gateway; run make test-jvm-durable"]
async fn jvm_traced_inbox_reconciles_callback_spans_with_reopened_state() {
    inbox_recovery(Receiver::Jvm { traced: true }, false).await;
}

#[tokio::test]
#[ignore = "requires built JVM gateway; run make test-jvm-durable"]
async fn jvm_traced_inbox_resumes_admitted_transaction_during_open() {
    inbox_recovery(Receiver::Jvm { traced: true }, true).await;
}

async fn scoped<F: std::future::Future>(traced: bool, id: u8, operation: F) -> F::Output {
    use parrot_api::trace::{TraceContext, TraceParent};
    let parent = traced
        .then(|| TraceContext::remote_parent(TraceParent::new([id; 16], [id + 1; 8]).unwrap()));
    parrot_api::trace::scope(parent, operation).await
}

#[tokio::test]
#[ignore = "requires OTP and the native inbox port; run make test-erl-durable"]
async fn erlang_inbox_keeps_business_state_and_sequence_after_lost_receipt() {
    inbox_recovery(Receiver::Erlang, false).await;
}

#[tokio::test]
#[ignore = "requires OTP and the native inbox port; run make test-erl-durable"]
async fn erlang_inbox_replays_admitted_transition_during_open() {
    inbox_recovery(Receiver::Erlang, true).await;
}

async fn inbox_recovery(language: Receiver, interrupted: bool) {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let binary = root.join("receiver");
    if matches!(language, Receiver::Cpp) {
        compile_cpp("test_durable_inbox.cpp", &binary).await;
    }
    let erlang = matches!(language, Receiver::Erlang);
    let traced = matches!(language, Receiver::Jvm { traced: true } | Receiver::Python) || erlang;
    if erlang {
        compile_erlang(
            root,
            &[
                "parrot_trace.erl",
                "parrot_inbox.erl",
                "tests/test_inbox_receiver.erl",
            ],
        )
        .await;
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
        let mut command = match language {
            Receiver::Cpp => cpp_program(&binary),
            Receiver::Python => python_program("run_durable_inbox.py"),
            Receiver::Jvm { .. } => jvm_program("parrot.protocol.jvm.RustInboxReceiver"),
            Receiver::Erlang => erlang_program(root, "test_inbox_receiver", "parrot-erl-inbox"),
        };
        command.arg(root).arg(phase);
        if matches!(language, Receiver::Jvm { traced: true }) {
            command.arg("traced");
        }
        command.kill_on_drop(true).spawn().unwrap()
    };
    tokio::time::timeout(Duration::from_secs(45), async {
        let mut first = launch(if interrupted { "admit" } else { "commit" });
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
        assert_eq!(scoped(traced, 7, async {first_outbox.handle().enqueue("counter:add", &[7]).await.unwrap()}).await, 1);
        wait_for_file(&mut first, &root.join("in-handler")).await;
        // Drop both real sockets before allowing the transition to finish.
        proxy_task.abort();
        assert!(proxy_task.await.unwrap_err().is_cancelled());
        fs::write(root.join("disconnected"), []).unwrap();
        if erlang {
            wait_for_file(&mut first, &root.join("crash-ready")).await;
            kill_port(&root.join("crash-ready")).await;
        }
        assert_eq!(first.wait().await.unwrap().code(), Some(86));
        assert_eq!(first_outbox.handle().status().last_acked, 0);
        first_outbox.close().await.unwrap();
        fs::remove_file(root.join("port")).unwrap();

        if interrupted && matches!(language, Receiver::Cpp) {
            assert!(launch("reject-recovery").wait().await.unwrap().success());
            assert!(!root.join("port").exists());
        }
        let mut second = launch(if interrupted { "recover-admit" } else { "recover" });
        wait_for_file(&mut second, &root.join("port")).await;
        let target = address(root);
        let mut recovered = outbox(&wal, &trusted, target, "ledger").await;
        let handle = recovered.handle();
        handle.wait_acked(1).await.unwrap();
        assert_eq!(handle.enqueue("counter:add", &[3]).await.unwrap(), 2);
        handle.wait_acked(2).await.unwrap();
        assert_eq!(handle.status().last_acked, 2);
        if matches!(language, Receiver::Jvm { .. }) || erlang {
            wait_for_file(&mut second, &root.join("checked-state")).await;
        }
        let guest = sender("guest.test", guest).await;
        let mut denied = outbox(&root.join("guest-wal"), &guest, target, "ledger").await;
        scoped(traced, 50, require_rejection(&denied, 50, "actor access denied")).await;
        denied.close().await.unwrap();
        guest.shutdown().await.unwrap();
        let errors = if matches!(language, Receiver::Cpp) {
            ["omitted state", "set_state failed (-4)", "set_state failed (-1)", "transition failed (1)"]
        } else {
            ["transition failed"; 4]
        };
        for (value, error) in (1..=4).zip(errors) {
            let mut rejected = outbox(&root.join(format!("bad-{value}")), &trusted, target, "bad-transition").await;
            scoped(traced, 10 + value, require_rejection(&rejected, value, error)).await;
            rejected.close().await.unwrap();
        }
        if matches!(language, Receiver::Cpp) {
            // Let the receiver accept the original fourth delivery, then resume its WAL.
            fs::write(root.join("allow-retry"), []).unwrap();
            let mut retry = outbox(&root.join("bad-4"), &trusted, target, "bad-transition").await;
            retry.handle().wait_acked(1).await.unwrap();
            assert_eq!(retry.handle().status().last_acked, 1);
            retry.close().await.unwrap();
        }
        recovered.close().await.unwrap();
        if matches!(language, Receiver::Jvm { .. }) || erlang {
            let mut closing = outbox(&root.join("closing"), &trusted, target, "closing").await;
            closing.handle().enqueue("counter:add", &[9]).await.unwrap();
            wait_for_file(&mut second, &root.join("closing-handler")).await;
            fs::write(root.join("finish"), []).unwrap();
            assert!(second.wait().await.unwrap().success());
            assert_eq!(closing.handle().status().last_acked, 0);
            closing.close().await.unwrap();
        } else {
            fs::write(root.join("finish"), []).unwrap();
            assert!(second.wait().await.unwrap().success());
        }
        trusted.shutdown().await.unwrap();
        assert!(launch("inspect").wait().await.unwrap().success());
        if erlang { verify_transaction_traces(root, interrupted, "beam", "PARROT_ERL_INBOX_EVIDENCE"); }
        if matches!(language, Receiver::Python) { verify_transaction_traces(root, interrupted, "python", "PARROT_PYTHON_INBOX_EVIDENCE"); }
        if matches!(language, Receiver::Jvm { traced: true }) { verify_jvm_traces(root, interrupted); }
        let (state, revision) = if matches!(language, Receiver::Cpp) { (14, 3) } else { (10, 2) };
        let language = match language { Receiver::Cpp => "CPP", Receiver::Python => "PYTHON", Receiver::Jvm { .. } => "JVM", Receiver::Erlang => "ERLANG" };
        let crash = if interrupted { "killed during callback at revision 0, recovered to 7 before reconnect" } else { "lost receipt at 7" };
        println!("{language}-INBOX PASS {crash}, ACK 0 -> 2, reopened state {state} at revision {revision}, guest and four invalid transitions denied");
    }).await.expect("transactional receiver deadline");
}

fn verify_transaction_traces(root: &Path, interrupted: bool, prefix: &str, evidence_env: &str) {
    use serde_json::Value;
    use std::collections::HashSet;
    let mut transaction_spans = HashSet::new();
    let sdk = std::env::var("PARROT_ERL_INBOX_SDK").as_deref() == Ok("1");
    let phases = if interrupted {
        ["admit", "recover-admit"]
    } else {
        ["commit", "recover"]
    };
    for phase in phases {
        let name = format!("{prefix}-{phase}.jsonl");
        let contents = fs::read_to_string(root.join(&name)).unwrap();
        let rows: Vec<Value> = contents
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let ledger: Vec<_> = rows
            .iter()
            .filter(|row| row["session"] == "ledger")
            .collect();
        let expected: &[u64] = match phase {
            "recover" => &[2],
            "recover-admit" => &[1, 2],
            _ => &[1],
        };
        let sequences: Vec<_> = ledger
            .iter()
            .map(|row| row["sequence"].as_u64().unwrap())
            .collect();
        assert_eq!(
            sequences, expected,
            "unexpected {prefix} transaction count in {phase}"
        );
        if phase.starts_with("recover") {
            for n in 1..=4 {
                assert!(
                    rows.iter()
                        .any(|row| row["session"] == "bad-transition" && row["value"] == n)
                );
            }
        } else {
            assert_eq!(rows.len(), 1);
        }
        for row in rows {
            if prefix == "beam" {
                assert_eq!(row["sdk"], sdk);
            }
            let value = row["value"].as_u64().unwrap();
            let traced_id = match row["session"].as_str().unwrap() {
                "ledger" if row["sequence"] == 1 => {
                    assert_eq!(row["previous"], 0);
                    assert_eq!(value, 7);
                    Some(7)
                }
                "ledger" => {
                    assert_eq!(row["previous"], 7);
                    assert_eq!(value, 3);
                    None
                }
                "bad-transition" => Some(10 + value),
                "closing" => None,
                other => panic!("unexpected session {other} in business callback"),
            };
            if let Some(id) = traced_id {
                assert_eq!(
                    row["trace"],
                    format!("{id:02X}").repeat(16),
                    "{prefix} transition lost its request trace"
                );
                let span = row["span"].as_str().unwrap();
                assert_eq!(span.len(), 16);
                assert_ne!(u64::from_str_radix(span, 16).unwrap(), 0);
                assert_ne!(
                    span,
                    format!("{:02X}", id + 1).repeat(8),
                    "expected the native transaction child"
                );
                assert!(
                    transaction_spans.insert(span.to_string()),
                    "reused a transaction span"
                );
            } else {
                assert!(row["trace"].is_null() && row["span"].is_null());
            }
        }
        if let Some(dir) = std::env::var_os(evidence_env) {
            fs::create_dir_all(&dir).unwrap();
            fs::copy(root.join(&name), Path::new(&dir).join(name)).unwrap();
        }
    }
    assert!(!root.join(format!("{prefix}-inspect.jsonl")).exists());
}

fn verify_jvm_traces(root: &Path, interrupted: bool) {
    use serde_json::Value;
    use std::collections::HashSet;
    let read = |name: &str| -> Vec<Value> {
        fs::read_to_string(root.join(name))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    };
    let mut ids = HashSet::new();
    let mut interrupted_span = None;
    if interrupted {
        let entered = read("callback-admit.jsonl");
        assert_eq!(entered.len(), 1);
        assert_eq!(entered[0]["trace"], "07".repeat(16));
        assert!(!root.join("sdk-admit.jsonl").exists());
        interrupted_span = Some(entered[0]["span"].clone());
    }
    let phases: &[&str] = if interrupted {
        &["recover-admit"]
    } else {
        &["commit", "recover"]
    };
    for &phase in phases {
        let callbacks = read(&format!("callback-{phase}.jsonl"));
        let spans = read(&format!("sdk-{phase}.jsonl"));
        let traced: Vec<_> = callbacks
            .iter()
            .filter(|row| row.get("trace").is_some())
            .collect();
        assert_eq!(spans.len(), traced.len());
        let ledger: Vec<_> = callbacks
            .iter()
            .filter(|row| row["session"] == "ledger")
            .collect();
        assert_eq!(
            ledger.len(),
            if interrupted { 2 } else { 1 },
            "unexpected business callback count"
        );
        if phase == "commit" {
            assert_eq!(callbacks.len(), 1);
            assert_eq!(spans.len(), 1);
            assert_eq!(ledger[0]["sequence"], 1);
        } else {
            if let Some(span) = &interrupted_span {
                assert_eq!(ledger[0]["sequence"], 1);
                assert_eq!(ledger[0]["trace"], "07".repeat(16));
                assert_ne!(&ledger[0]["span"], span);
            }
            let plain = ledger.last().unwrap();
            assert_eq!(plain["sequence"], 2);
            assert!(
                plain.get("trace").is_none(),
                "plain request inherited a trace"
            );
            for value in 1..=4 {
                assert!(
                    traced
                        .iter()
                        .any(|row| row["session"] == "bad-transition" && row["payload"] == value)
                );
            }
        }
        for (span, row) in spans.iter().zip(traced) {
            let payload = u8::try_from(row["payload"].as_u64().unwrap()).unwrap();
            let success = row["session"] == "ledger";
            let id = if success { 7 } else { 10 + payload };
            assert_eq!(row["trace"], format!("{id:02x}").repeat(16));
            assert_eq!(span["trace"], row["trace"]);
            assert_eq!(span["span"], row["span"]);
            assert_eq!(span["request"], format!("{:02x}", id + 1).repeat(8));
            assert_eq!(span["name"], "parrot.jvm.inbox.transition");
            assert_eq!(span["status"], if success { "UNSET" } else { "ERROR" });
            assert_ne!(span["transaction"], span["request"]);
            for key in ["transaction", "span"] {
                let value = span[key].as_str().unwrap();
                assert!(
                    value.len() == 16
                        && value.bytes().all(|c| c.is_ascii_hexdigit())
                        && value != "0000000000000000"
                );
                assert!(
                    ids.insert(value.to_owned()),
                    "reused transaction or callback identity"
                );
            }
        }
        if let Some(dir) = std::env::var_os("PARROT_JVM_INBOX_EVIDENCE") {
            fs::create_dir_all(&dir).unwrap();
            if interrupted {
                fs::copy(
                    root.join("callback-admit.jsonl"),
                    Path::new(&dir).join("callback-admit.jsonl"),
                )
                .unwrap();
            }
            for prefix in ["sdk", "callback"] {
                let name = format!("{prefix}-{phase}.jsonl");
                fs::copy(root.join(&name), Path::new(&dir).join(name)).unwrap();
            }
        }
    }
    assert!(!root.join("sdk-inspect.jsonl").exists());
    println!(
        "JVM-INBOX TRACE PASS traced commit, plain continuation, four failed transitions, no duplicate after reopen"
    );
}
