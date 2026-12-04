// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_api::errors::ActorError;
use serde_json::{json, Value};
use std::os::unix::process::ExitStatusExt;

fn records(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

async fn request(actor: parrot_remote::RemoteActorRef, id: u8) -> Result<Value, ActorError> {
    let payload = Box::new(Payload(vec![id]));
    let reply = TraceContext::remote_parent(TraceParent::new([id; 16], [id + 1; 8]).unwrap())
        .scope(async {
            actor
                .send_with_timeout(payload, Some(Duration::from_secs(15)))
                .await
        })
        .await?;
    Ok(serde_json::from_slice(&reply.downcast::<Payload>().unwrap().0).unwrap())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Erlang and its OpenTelemetry SDK; run make test-erl-causal-rust"]
async fn accepted_ask_survives_caller_disconnect_and_records_receiver_exit() {
    for phase in ["disconnect", "kill-before", "kill-after"] {
        exercise(phase).await;
    }
}

async fn exercise(phase: &str) {
    let parent = std::env::var_os("PARROT_ERLANG_CAUSAL_EVIDENCE").unwrap();
    std::fs::create_dir_all(&parent).unwrap();
    let dir = tempfile::Builder::new()
        .prefix(&format!("ask-{phase}-"))
        .tempdir_in(parent)
        .unwrap()
        .keep();
    let log = std::fs::File::create(dir.join("gateway.log")).unwrap();
    let mut child = tokio::process::Command::new("erl")
        .args(["-noshell", "-pa"])
        .arg(std::env::var_os("PARROT_ERLANG_CAUSAL_CLASSES").unwrap())
        .args(["-eval", "causal_exit_fixture:run()."])
        .env("PARROT_NODE_ID", "erlang-exit")
        .env("PARROT_ERLANG_CAUSAL_RECEIPT", &dir)
        .env("PARROT_EXIT_PHASE", phase)
        .env("ERL_CRASH_DUMP", dir.join("crash.dump"))
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let ready = receipt(&dir.join("ready.json")).await;
    assert_eq!(ready["pid"], child.id().unwrap());
    let port = u16::try_from(ready["port"].as_u64().unwrap()).unwrap();
    let client = RemoteActorSystem::new(
        RemoteConfig::tcp("erlang-exit-caller", None),
        Arc::new(NoLookup),
    )
    .unwrap();
    client.start().await.unwrap();
    client
        .connect(&NodeAddr::tcp("erlang-exit", ([127, 0, 0, 1], port).into()))
        .await
        .unwrap();
    let actor = client.remote_ref("parrot://erlang-exit/user/exit").unwrap();
    let control = request(actor.clone(), 1).await.unwrap();
    let subject = tokio::spawn(request(actor, 7));
    let entered = receipt(&dir.join("barrier.json")).await;
    let business = dir.join("business.jsonl");
    let exports = dir.join("export.jsonl");
    assert_eq!(
        records(&business).len(),
        if phase == "kill-after" { 4 } else { 3 }
    );
    assert_eq!(records(&exports).len(), 1);
    assert!(!subject.is_finished());
    if phase == "disconnect" {
        tokio::time::timeout(Duration::from_secs(5), client.shutdown())
            .await
            .unwrap()
            .unwrap();
    } else {
        child.start_kill().unwrap();
    }
    let err = tokio::time::timeout(Duration::from_secs(8), subject)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(
        matches!(&err, ActorError::InternalError(s) if s == "remote connection lost"),
        "{err:?}"
    );
    assert!(client.callbacks.is_empty());
    if phase == "disconnect" {
        assert_eq!(records(&business).len(), 3);
        std::fs::write(dir.join("release"), []).unwrap();
        std::fs::write(dir.join("stop"), []).unwrap();
    }
    let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
        .await
        .unwrap()
        .unwrap();
    if phase == "disconnect" {
        assert!(status.success(), "{status}");
    } else {
        assert_eq!(status.signal(), Some(libc::SIGKILL));
        client.shutdown().await.unwrap();
    }
    let mut expected_business = Vec::new();
    let mut expected_exports = Vec::new();
    for (row, id) in [(control, 1u8), (entered, 7)] {
        assert_eq!(row["id"], id);
        assert_eq!(row["trace"], format!("{id:02x}").repeat(16));
        let parent = format!("{:02x}", id + 1).repeat(8);
        let span = row["span"].as_str().unwrap();
        assert_eq!(span.len(), 16);
        assert_ne!(u64::from_str_radix(span, 16).unwrap(), 0);
        assert_ne!(span, parent);
        let mut event = row.clone();
        event["event"] = json!("entered");
        expected_business.push(event.clone());
        if id == 1 || phase != "kill-before" {
            event["event"] = json!("committed");
            expected_business.push(event);
        }
        if id == 1 || phase == "disconnect" {
            expected_exports.push(
                json!({"trace":row["trace"],"span":span,"parent":parent,"outcome":"Returned"}),
            );
        }
    }
    assert_eq!(records(&business), expected_business);
    assert_eq!(records(&exports), expected_exports);
    std::fs::write(
        dir.join("caller.json"),
        serde_json::to_vec_pretty(&json!({
            "phase":phase,"error":err.to_string(),"pending_callbacks":client.callbacks.len(),
            "code":status.code(),"signal":status.signal()
        }))
        .unwrap(),
    )
    .unwrap();
}
