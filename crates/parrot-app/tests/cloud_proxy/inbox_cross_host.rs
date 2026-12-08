// SPDX-License-Identifier: AGPL-3.0-only
use super::rollback::{send, success, transfer_command};
use super::*;
use parrot_remote::durable::{DurableOutbox, OutboxConfig};
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

// The SSH harness performs the remote CLI operations. Keep the actual sender,
// WAL and mTLS session identity alive across both changes of endpoint owner.
async fn exchange(channel: &mut BufReader<UnixStream>, event: serde_json::Value) -> String {
    let mut line = event.to_string();
    line.push('\n');
    channel.get_mut().write_all(line.as_bytes()).await.unwrap();
    line.clear();
    let count = tokio::time::timeout(Duration::from_secs(90), channel.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    assert_ne!(count, 0, "SSH harness exited");
    line.trim_end().to_owned()
}

#[tokio::test]
#[ignore = "run scripts/check_inbox_cross_host.py with a second host and its Linux runner"]
async fn interrupted_upload_and_return() {
    let socket = std::env::var_os("PARROT_TEST_CROSSHOST_SOCKET").unwrap();
    let mut channel = BufReader::new(UnixStream::connect(socket).await.unwrap());
    let bin = PathBuf::from(std::env::var_os("VERSIONED_INBOX_EXAMPLE").unwrap());
    let dir = Scratch::new();
    let wal = Scratch::new();
    let ca = pki::Pki::new();
    let node_id =
        std::env::var("PARROT_TEST_CROSSHOST_NODE").unwrap_or_else(|_| "warehouse.test".into());
    let node = node_id.as_str();
    let path = "/user/orders";
    let mut source = inbox_manifest(&dir, "parrot.counter.v1");
    provision(&dir, &mut source, node, ca.node(node));
    let (mut running, endpoint) = launch_binary(&dir, &source, &bin).await;
    let mut target = source.clone();
    target.version = "2.0.0".into();
    let cfg = target.components[0].config.as_mut().unwrap();
    cfg.insert("directory".into(), "/lab/inbox".into());
    cfg.insert("handler".into(), "example.counter.v2".into());
    std::fs::write(dir.0.join("remote.toml"), target.to_toml().unwrap()).unwrap();
    let ticket = exchange(
        &mut channel,
        json!({
            "stage":"prepare", "dir":dir.0, "port":endpoint.port()
        }),
    )
    .await;

    let sender = RemoteActorSystem::new(
        RemoteConfig::tcp("writer.test", None).with_mtls(ca.node("writer.test"), []),
        Arc::new(Empty),
    )
    .unwrap();
    sender.start().await.unwrap();
    let mut out = DurableOutbox::open(
        &wal.0,
        &sender,
        NodeAddr::tcp(node, endpoint),
        path,
        "stable",
        OutboxConfig {
            transactional: true,
            retry_max: Duration::from_millis(250),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let first: u64 =
        std::env::var("PARROT_TEST_CROSSHOST_INITIAL").map_or(11, |v| v.parse().unwrap());
    send(&out, first, 1).await;
    stop(&mut running).await;
    let sealed = success(transfer_command(&bin, &dir, &source, &["--seal-for", &ticket]).await);
    let mut lines = sealed.lines();
    let snapshot = lines.next().unwrap().strip_prefix("snapshot ").unwrap();
    let receipt = lines.next().unwrap().strip_prefix("receipt ").unwrap();
    assert_eq!(enqueue(&out, 31).await, 2);
    let offline = out.handle().status();
    assert_eq!((offline.pending, offline.last_acked), (1, 1));
    let installed = exchange(
        &mut channel,
        json!({
            "stage":"install", "snapshot":snapshot, "receipt":receipt,
            "acked":offline.last_acked, "pending":offline.pending
        }),
    )
    .await;
    assert!(installed == "ready" || installed == "cohort");
    wait_ack(&out, 2).await;

    let returned = dir.0.join("returned");
    std::fs::create_dir(&returned).unwrap();
    if installed == "cohort" {
        let mut template = source;
        template.components[0]
            .config
            .as_mut()
            .unwrap()
            .insert("directory".into(), "/rollback/live/orders".into());
        std::fs::write(
            dir.0.join("rollback-template.toml"),
            template.to_toml().unwrap(),
        )
        .unwrap();
        assert_eq!(
            exchange(
                &mut channel,
                json!({"stage":"return","acked":out.handle().status().last_acked})
            )
            .await,
            "queue"
        );
        assert_eq!(enqueue(&out, 5).await, 3);
        let status = out.handle().status();
        assert_eq!((status.pending, status.last_acked), (1, 2));
        assert_eq!(
            exchange(
                &mut channel,
                json!({"stage":"pending","acked":status.last_acked,"pending":status.pending})
            )
            .await,
            "ready"
        );
        wait_ack(&out, 3).await;
        assert_eq!(exchange(&mut channel, json!({"stage":"readback","file":returned.join("inbox.state"),"acked":out.handle().status().last_acked})).await, "copied");
    } else {
        let mut rollback = source;
        rollback.components[0]
            .config
            .as_mut()
            .unwrap()
            .insert("directory".into(), returned.to_str().unwrap().into());
        rollback.config_overlay.as_mut().unwrap()["remote"]["node"]
            .as_table_mut()
            .unwrap()
            .insert("bind".into(), endpoint.to_string().into());
        let prepared = success(transfer_command(&bin, &dir, &rollback, &["--prepare"]).await);
        let input = dir.0.join("return.snapshot");
        let return_receipt = exchange(
            &mut channel,
            json!({
                "stage":"return", "ticket":prepared.trim().strip_prefix("ticket ").unwrap(),
                "file":input, "acked":out.handle().status().last_acked
            }),
        )
        .await;
        let flags = [
            "--receive",
            input.to_str().unwrap(),
            "--receipt",
            &return_receipt,
        ];
        let received = success(transfer_command(&bin, &dir, &rollback, &flags).await);
        assert_eq!(
            received.trim_end(),
            "received inbox orders at delivery revision 2"
        );
        let (mut running, back) = launch_binary(&dir, &rollback, &bin).await;
        assert_eq!(back, endpoint);
        send(&out, 5, 3).await;
        stop(&mut running).await;

        // Both receipts came from real seals. Once business has advanced,
        // a late retry must identify the original install without rewriting it.
        let state_path = returned.join("inbox.state");
        let advanced = std::fs::read(&state_path).unwrap();
        let replayed = success(transfer_command(&bin, &dir, &rollback, &flags).await);
        assert_eq!(replayed, received);
        let conflict = transfer_command(
            &bin,
            &dir,
            &rollback,
            &["--receive", snapshot, "--receipt", receipt],
        )
        .await;
        assert_eq!(conflict.status.code(), Some(1));
        let reason = String::from_utf8(conflict.stderr).unwrap();
        assert!(
            reason.contains("destination contains a different transfer"),
            "{reason}"
        );
        assert_eq!(std::fs::read(state_path).unwrap(), advanced);
        eprintln!(
            "return replay: {}, earlier transfer refused: {}",
            replayed.trim(),
            reason.trim()
        );
    }
    let mut inbox = InboxHandler::named("parrot.counter.v1")
        .unwrap()
        .open(&returned, node, path)
        .await
        .unwrap();
    let state = inbox.handle().snapshot();
    let balance = u64::from_le_bytes(state.state.as_ref().try_into().unwrap());
    let acked = out.handle().status().last_acked;
    assert_eq!(
        (balance, state.revision, state.streams, acked),
        (first + 36, 3, 1, 3)
    );
    inbox.close().await.unwrap();
    out.close().await.unwrap();
    sender.shutdown().await.unwrap();
    assert_eq!(
        exchange(
            &mut channel,
            json!({
                "stage":"verified", "balance":balance, "revision":state.revision,
                "streams":state.streams, "acked":acked
            })
        )
        .await,
        "done"
    );
}
