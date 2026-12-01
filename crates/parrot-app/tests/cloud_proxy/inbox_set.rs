// SPDX-License-Identifier: AGPL-3.0-only
use super::rollback::{send, success};
use super::*;
use parrot_remote::durable::OutboxConfig;
use std::{collections::BTreeMap, path::Path};

async fn cli(
    dir: &Scratch,
    bin: &Path,
    manifest: &AppManifest,
    command: &str,
    flags: &[&str],
) -> std::process::Output {
    std::fs::write(dir.0.join("transfer.toml"), manifest.to_toml().unwrap()).unwrap();
    let mut cmd = tokio::process::Command::new(bin);
    for (key, _) in std::env::vars_os().filter(|(k, _)| k.to_string_lossy().starts_with("PARROT_"))
    {
        cmd.env_remove(key);
    }
    tokio::time::timeout(
        Duration::from_secs(15),
        cmd.current_dir(&dir.0)
            .kill_on_drop(true)
            .args([command, "--manifest", "transfer.toml"])
            .args(flags)
            .output(),
    )
    .await
    .unwrap()
    .unwrap()
}

async fn transfer_set(
    dir: &Scratch,
    bin: &Path,
    source: &AppManifest,
    target: &AppManifest,
    root: &Path,
) {
    let root_arg = root.to_str().unwrap();
    let command = "migrate-inbox-set";
    let prepare = ["--directory", root_arg, "--prepare"];
    let prepared = success(cli(dir, bin, target, command, &prepare).await);
    let tickets: BTreeMap<String, String> =
        serde_json::from_str(prepared.trim().strip_prefix("tickets ").unwrap()).unwrap();
    assert_eq!(
        tickets.keys().map(String::as_str).collect::<Vec<_>>(),
        ["ledger", "orders"]
    );
    let mut transfers = BTreeMap::new();
    for (name, ticket) in &tickets {
        let sealed = success(
            cli(
                dir,
                bin,
                source,
                "migrate-inbox",
                &["--component", name, "--seal-for", ticket],
            )
            .await,
        );
        let mut lines = sealed.lines();
        let snapshot = lines.next().unwrap().strip_prefix("snapshot ").unwrap();
        let receipt = lines.next().unwrap().strip_prefix("receipt ").unwrap();
        let copy = root.join(format!("{name}.snapshot"));
        std::fs::copy(snapshot, &copy).unwrap();
        transfers.insert(name, serde_json::json!({"snapshot":copy,"receipt":receipt}));
    }
    let last = root.join("orders.snapshot");
    let intact = std::fs::read(&last).unwrap();
    std::fs::write(&last, &intact[..intact.len() / 2]).unwrap();
    let inputs = root.join("transfers.json");
    std::fs::write(&inputs, serde_json::to_vec(&transfers).unwrap()).unwrap();
    let receive = [
        "--directory",
        root_arg,
        "--receive",
        inputs.to_str().unwrap(),
    ];
    let refused = cli(dir, bin, target, command, &receive).await;
    assert!(
        !refused.status.success()
            && String::from_utf8_lossy(&refused.stderr)
                .contains("orders: invalid inbox input: transfer digest mismatch"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );
    assert!(root.join("members/ledger/inbox.state").is_file());
    for name in tickets.keys() {
        let result = InboxHandler::named("parrot.counter.v1")
            .unwrap()
            .open(
                &root.join("live").join(name),
                "warehouse.test",
                &format!("/user/{name}"),
            )
            .await;
        assert!(result.is_err(), "incomplete set opened {name}");
    }
    assert_eq!(
        success(cli(dir, bin, target, command, &prepare).await),
        prepared
    );
    std::fs::write(&last, &intact).unwrap();
    if target.version == "1.0.0" {
        let stock = Path::new(env!("CARGO_BIN_EXE_parrot-app"));
        let refused = cli(dir, stock, target, command, &receive).await;
        assert!(
            !refused.status.success()
                && String::from_utf8_lossy(&refused.stderr).contains(
                    "orders: invalid inbox input: no state migration linked for target handler"
                ),
            "{}",
            String::from_utf8_lossy(&refused.stderr)
        );
        for name in tickets.keys() {
            assert!(!root.join("live").join(name).join("inbox.state").exists());
        }
        assert_eq!(std::fs::read(&last).unwrap(), intact);
        assert_eq!(
            success(cli(dir, bin, target, command, &prepare).await),
            prepared
        );
    }
    let published = success(cli(dir, bin, target, command, &receive).await);
    let revisions: BTreeMap<String, u64> =
        serde_json::from_str(published.trim().strip_prefix("revisions ").unwrap()).unwrap();
    assert_eq!(
        revisions.keys().collect::<Vec<_>>(),
        tickets.keys().collect::<Vec<_>>()
    );
    assert!(revisions
        .values()
        .all(|r| *r == if target.version == "2.0.0" { 1 } else { 2 }));
    assert_eq!(
        success(cli(dir, bin, target, command, &receive).await),
        published
    );
}

#[tokio::test]
#[ignore = "requires VERSIONED_INBOX_EXAMPLE and PARROT_TEST_LEGACY_COUNTER_RUNNER"]
async fn two_inboxes_publish_and_roll_back_together_after_a_partial_transfer() {
    let bin = PathBuf::from(std::env::var_os("VERSIONED_INBOX_EXAMPLE").unwrap());
    let old_bin = PathBuf::from(std::env::var_os("PARROT_TEST_LEGACY_COUNTER_RUNNER").unwrap());
    let dir = Scratch::new();
    let wal = Scratch::new();
    let ca = pki::Pki::new();
    let node = "warehouse.test";
    let mut old = inbox_manifest(&dir, "parrot.counter.v1");
    let mut ledger = old.components[0].clone();
    ledger.name = "ledger".into();
    ledger.config.as_mut().unwrap().insert(
        "directory".into(),
        dir.0.join("ledger").to_str().unwrap().into(),
    );
    old.components.push(ledger);
    provision(&dir, &mut old, node, ca.node(node));
    let (mut running, addr) = launch_binary(&dir, &old, &old_bin).await;
    old.config_overlay.as_mut().unwrap()["remote"]["node"]
        .as_table_mut()
        .unwrap()
        .insert("bind".into(), addr.to_string().into());
    let sender = RemoteActorSystem::new(
        RemoteConfig::tcp("writer.test", None).with_mtls(ca.node("writer.test"), []),
        Arc::new(Empty),
    )
    .unwrap();
    sender.start().await.unwrap();
    let mut writers = Vec::new();
    for name in ["ledger", "orders"] {
        writers.push(
            DurableOutbox::open(
                &wal.0.join(name),
                &sender,
                NodeAddr::tcp(node, addr),
                &format!("/user/{name}"),
                "stable",
                OutboxConfig {
                    transactional: true,
                    retry_max: Duration::from_millis(250),
                    ..Default::default()
                },
            )
            .await
            .unwrap(),
        );
    }
    send(&writers[0], 7, 1).await;
    send(&writers[1], 11, 1).await;
    stop(&mut running).await;
    let target = |root: &Path, handler: &str, version: &str| {
        let mut manifest = old.clone();
        manifest.version = version.into();
        for spec in &mut manifest.components {
            let config = spec.config.as_mut().unwrap();
            config.insert(
                "directory".into(),
                root.join("live").join(&spec.name).to_str().unwrap().into(),
            );
            if spec.name == "orders" {
                config.insert("handler".into(), handler.into());
            }
        }
        manifest
    };
    let next_root = tempfile::tempdir().unwrap();
    let back_root = tempfile::tempdir().unwrap();
    let next_root = next_root.path().canonicalize().unwrap();
    let back_root = back_root.path().canonicalize().unwrap();
    let next = target(&next_root, "example.counter.v2", "2.0.0");
    let back = target(&back_root, "parrot.counter.v1", "1.0.0");
    transfer_set(&dir, &bin, &old, &next, &next_root).await;
    let (mut running, _) = launch_binary(&dir, &next, &bin).await;
    send(&writers[0], 17, 2).await;
    send(&writers[1], 31, 2).await;
    stop(&mut running).await;
    let repeated = success(
        cli(
            &dir,
            &bin,
            &next,
            "migrate-inbox-set",
            &[
                "--directory",
                next_root.to_str().unwrap(),
                "--receive",
                next_root.join("transfers.json").to_str().unwrap(),
            ],
        )
        .await,
    );
    assert_eq!(repeated.trim(), r#"revisions {"ledger":1,"orders":1}"#);
    transfer_set(&dir, &bin, &next, &back, &back_root).await;
    let (mut running, _) = launch_binary(&dir, &back, &old_bin).await;
    send(&writers[0], 3, 3).await;
    send(&writers[1], 5, 3).await;
    stop(&mut running).await;
    for (name, want) in [("ledger", 27u64), ("orders", 47u64)] {
        let mut inbox = InboxHandler::named("parrot.counter.v1")
            .unwrap()
            .open(
                &back_root.join("live").join(name),
                node,
                &format!("/user/{name}"),
            )
            .await
            .unwrap();
        let state = inbox.handle().snapshot();
        assert_eq!((state.revision, state.streams), (3, 1));
        assert_eq!(state.state.as_ref(), want.to_le_bytes());
        inbox.close().await.unwrap();
    }
    for writer in &mut writers {
        writer.close().await.unwrap();
    }
    sender.shutdown().await.unwrap();
}
