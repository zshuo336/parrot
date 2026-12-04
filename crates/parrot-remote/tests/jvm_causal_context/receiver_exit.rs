// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_api::errors::ActorError;
use serde_json::{json, Value};
use std::{fs::File, io::Write, os::unix::process::ExitStatusExt, path::PathBuf};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

#[path = "graceful.rs"]
mod graceful;

struct ConfirmationBarrier {
    persisted: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
}

async fn collect(
    listener: TcpListener,
    path: PathBuf,
    first: oneshot::Sender<()>,
    mut confirmation: Option<ConfirmationBarrier>,
) {
    let (socket, _) = listener.accept().await.unwrap();
    let (reader, mut writer) = socket.into_split();
    let mut lines = BufReader::new(reader).lines();
    let mut file = File::create(path).unwrap();
    let mut first = Some(first);
    while let Some(line) = lines.next_line().await.unwrap() {
        let _: Value = serde_json::from_str(&line).unwrap();
        writeln!(file, "{line}").unwrap();
        file.sync_data().unwrap();
        if first.is_none() {
            if let Some(gate) = confirmation.take() {
                gate.persisted.send(()).unwrap();
                gate.release.await.unwrap();
            }
        }
        writer.write_all(&[1]).await.unwrap();
        if let Some(first) = first.take() {
            first.send(()).unwrap();
        }
    }
}

fn records(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

async fn connected_client(port: u16) -> Arc<RemoteActorSystem> {
    let client = RemoteActorSystem::new(
        RemoteConfig::tcp("rust-exit-caller", None),
        Arc::new(NoLookup),
    )
    .unwrap();
    client.start().await.unwrap();
    client
        .connect(&NodeAddr::tcp(
            "jvm-causal-gw",
            ([127, 0, 0, 1], port).into(),
        ))
        .await
        .unwrap();
    client
}

async fn ask_with_parent(
    actor: parrot_remote::RemoteActorRef,
    id: u8,
) -> Result<Value, ActorError> {
    TraceContext::remote_parent(TraceParent::new([id; 16], [id + 1; 8]).unwrap())
        .scope(async {
            actor
                .send_with_timeout(Box::new(Payload(vec![id])), Some(Duration::from_secs(15)))
                .await
        })
        .await
        .map(|value| serde_json::from_slice(&value.downcast::<Payload>().unwrap().0).unwrap())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the Maven test classpath; run make test-jvm-causal"]
async fn independent_receiver_exit_reconciles_commits_replies_and_export() {
    for phase in ["reply", "kill-before", "kill-after"] {
        exercise(phase).await;
    }
}

async fn exercise(phase: &str) {
    let directory = evidence_directory(&format!("jvm-{phase}-"));
    let root = directory.path();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let collector_port = listener.local_addr().unwrap().port();
    let (first, persisted) = oneshot::channel();
    let collector = tokio::spawn(collect(listener, root.join("external.jsonl"), first, None));
    let log = File::create(root.join("gateway.log")).unwrap();
    let mut child = tokio::process::Command::new("java")
        .arg("-cp")
        .arg(std::env::var_os("PARROT_JVM_CP").expect("JVM test classpath"))
        .arg("parrot.protocol.jvm.RustCausalGatewayFixture")
        .arg(root)
        .arg(phase)
        .arg(collector_port.to_string())
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let ready = receipt(&root.join("ready.json")).await;
    assert_eq!(ready["pid"], child.id().unwrap());
    let port = u16::try_from(ready["port"].as_u64().unwrap()).unwrap();
    let client = connected_client(port).await;
    let actor = client
        .remote_ref("parrot://jvm-causal-gw/jvm/user/context")
        .unwrap();
    let ask = |id| tokio::spawn(ask_with_parent(actor.clone(), id));
    let control = ask(1).await.unwrap().unwrap();
    tokio::time::timeout(Duration::from_secs(10), persisted)
        .await
        .unwrap()
        .unwrap();
    let subject = ask(7);
    if phase != "reply" {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !root.join("barrier").exists() {
                assert!(!subject.is_finished(), "{phase}: premature business reply");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("receiver must reach its business barrier");
        child.start_kill().unwrap();
    }
    let result = tokio::time::timeout(Duration::from_secs(8), subject)
        .await
        .unwrap()
        .unwrap();
    let outcome = if phase == "reply" {
        let reply = result.unwrap();
        actor.deliver(Box::new(Payload(vec![255]))).await.unwrap();
        json!({"reply": reply})
    } else {
        let error = result.unwrap_err();
        assert!(
            matches!(&error, ActorError::InternalError(s) if s == "remote connection lost"),
            "{error:?}"
        );
        json!({"error":error.to_string()})
    };
    assert!(client.callbacks.is_empty());
    let status = tokio::time::timeout(Duration::from_secs(15), child.wait())
        .await
        .unwrap()
        .unwrap();
    if phase == "reply" {
        assert!(status.success());
    } else {
        assert_eq!(status.signal(), Some(libc::SIGKILL));
    }
    tokio::time::timeout(Duration::from_secs(10), collector)
        .await
        .expect("collector stream EOF")
        .unwrap();
    client.shutdown().await.unwrap();
    let ledger = records(&root.join("business.jsonl"));
    let spans = records(&root.join("external.jsonl"));
    let committed = phase != "kill-before";
    assert_eq!(ledger.len(), if committed { 4 } else { 3 });
    assert_eq!(spans.len(), if phase == "reply" { 2 } else { 1 });
    for (index, id) in [(0, 1u8), (1, 7)] {
        let row = &ledger[index * 2];
        assert_eq!(row["event"], "entered");
        assert_eq!(row["payload"], format!("{id:02x}"));
        assert_eq!(row["trace"], format!("{id:02x}").repeat(16));
        assert_eq!(row["parent_trace"], row["trace"]);
        assert_eq!(row["parent_span"], format!("{:02x}", id + 1).repeat(8));
        let span = row["span"].as_str().unwrap();
        assert!(span.len() == 16 && span.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(span, "0".repeat(16));
        assert_ne!(row["span"], row["parent_span"]);
        if index == 0 || committed {
            let mut expected = row.clone();
            expected["event"] = json!("committed");
            assert_eq!(ledger[index * 2 + 1], expected);
        }
        if index == 0 || phase == "reply" {
            let reply = if index == 0 {
                &control
            } else {
                &outcome["reply"]
            };
            let mut expected = reply.clone();
            expected["event"] = json!("entered");
            assert_eq!(*row, expected);
            assert_eq!(
                spans[index],
                json!({"trace":row["trace"],"span":row["span"],"parent_span":row["parent_span"]})
            );
        }
    }
    assert_eq!(root.join("retired.json").exists(), phase == "reply");
    std::fs::write(root.join("caller.json"), serde_json::to_vec_pretty(&json!({
        "phase":phase,"outcome":outcome,"subject_trace":"07".repeat(16),"subject_parent":"08".repeat(8),
        "signal":status.signal(),"exit_code":status.code(),"pending_callbacks":client.callbacks.len()
    })).unwrap()).unwrap();
}
