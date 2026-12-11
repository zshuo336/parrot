// SPDX-License-Identifier: AGPL-3.0-only
use super::rollback::{send, success};
use super::*;
use parrot_remote::durable::OutboxConfig;
use std::{
    collections::BTreeMap, io::Write, os::fd::OwnedFd, os::unix::net::UnixStream, path::Path,
};

async fn cli(
    dir: &Scratch,
    bin: &Path,
    manifest: &AppManifest,
    command: &str,
    flags: &[&str],
) -> std::process::Output {
    let mut cmd = command_for(dir, bin, manifest, command, flags);
    tokio::time::timeout(Duration::from_secs(15), cmd.output())
        .await
        .unwrap()
        .unwrap()
}

fn command_for(
    dir: &Scratch,
    bin: &Path,
    manifest: &AppManifest,
    command: &str,
    flags: &[&str],
) -> tokio::process::Command {
    std::fs::write(dir.0.join("transfer.toml"), manifest.to_toml().unwrap()).unwrap();
    let mut cmd = tokio::process::Command::new(bin);
    for (key, _) in std::env::vars_os().filter(|(k, _)| k.to_string_lossy().starts_with("PARROT_"))
    {
        cmd.env_remove(key);
    }
    cmd.current_dir(&dir.0)
        .kill_on_drop(true)
        .args([command, "--manifest", "transfer.toml"])
        .args(flags);
    cmd
}

async fn interrupted_seal(
    dir: &Scratch,
    bin: &Path,
    source: &AppManifest,
    source_root: &Path,
    tickets: &BTreeMap<String, String>,
) -> BTreeMap<String, serde_json::Value> {
    let command = "migrate-inbox-set";
    let root = source_root.to_str().unwrap();
    let ticket_file = dir.0.join("outgoing.json");
    std::fs::write(&ticket_file, serde_json::to_vec(tickets).unwrap()).unwrap();
    let seal = [
        "--directory",
        root,
        "--seal-for",
        ticket_file.to_str().unwrap(),
    ];
    let mut last = source.clone();
    last.components.retain(|c| c.name == "orders");
    let (mut writer, _) = launch_binary(dir, &last, bin).await;
    let first = source_root.join("live/ledger/inbox.state");
    let record = source_root.join("group.json");
    let original = std::fs::read(&first).unwrap();
    let before = std::fs::read(&record).unwrap();
    let busy = cli(dir, bin, source, command, &seal).await;
    let error = String::from_utf8_lossy(&busy.stderr);
    assert!(
        !busy.status.success() && error.contains("orders:") && error.contains("owner lock"),
        "{error}"
    );
    assert_eq!(std::fs::read(&first).unwrap(), original);
    assert_eq!(std::fs::read(&record).unwrap(), before);
    stop(&mut writer).await;

    // Backpressure the first durable per-member progress line so SIGKILL
    // lands between members without a timing race or a production failpoint.
    let (_reader, mut sink) = UnixStream::pair().unwrap();
    sink.set_nonblocking(true).unwrap();
    for chunk in [&[0; 4096][..], &[0][..]] {
        loop {
            match sink.write(chunk) {
                Ok(n) => assert!(n > 0),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("{e}"),
            }
        }
    }
    sink.set_nonblocking(false).unwrap();
    let mut child = command_for(dir, bin, source, command, &seal)
        .stderr(OwnedFd::from(sink))
        .spawn()
        .unwrap();
    let sealed = source_root
        .join("members/ledger")
        .join(format!("inbox.sealed-{}", tickets["ledger"]));
    tokio::time::timeout(Duration::from_secs(15), async {
        while !sealed.is_file() {
            assert!(child.try_wait().unwrap().is_none());
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    child.start_kill().unwrap();
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(child.wait().await.unwrap().signal(), Some(libc::SIGKILL));
    assert_eq!(std::fs::read(&sealed).unwrap(), original);
    let second = source_root.join("members/orders/inbox.state");
    let remaining = std::fs::read(&second).unwrap();
    let old = PathBuf::from(std::env::var_os("PARROT_TEST_LEGACY_COUNTER_RUNNER").unwrap());
    last.components[0]
        .config
        .as_mut()
        .unwrap()
        .insert("handler".into(), "parrot.counter.v1".into());
    let blocked = cli(dir, &old, &last, "run", &["--bind", "127.0.0.1:0"]).await;
    let error = String::from_utf8_lossy(&blocked.stderr);
    assert!(
        !blocked.status.success() && error.contains("Not a directory"),
        "{error}"
    );
    let mut wrong = tickets.clone();
    wrong.insert("orders".into(), uuid::Uuid::new_v4().to_string());
    std::fs::write(&ticket_file, serde_json::to_vec(&wrong).unwrap()).unwrap();
    let refused = cli(dir, bin, source, command, &seal).await;
    assert!(
        !refused.status.success()
            && String::from_utf8_lossy(&refused.stderr).contains("different destination tickets")
    );
    let replay = source_root.join("transfers.json");
    let refused = cli(
        dir,
        bin,
        source,
        command,
        &["--directory", root, "--receive", replay.to_str().unwrap()],
    )
    .await;
    assert!(
        !refused.status.success()
            && String::from_utf8_lossy(&refused.stderr).contains("reserved for outgoing transfer")
    );
    assert_eq!(std::fs::read(&second).unwrap(), remaining);
    std::fs::write(&ticket_file, serde_json::to_vec(tickets).unwrap()).unwrap();
    let recovered = success(cli(dir, bin, source, command, &seal).await);
    assert_eq!(
        success(cli(dir, bin, source, command, &seal).await),
        recovered
    );
    let transfers: BTreeMap<String, serde_json::Value> =
        serde_json::from_str(recovered.trim().strip_prefix("transfers ").unwrap()).unwrap();
    assert_eq!(
        std::fs::read(transfers["orders"]["snapshot"].as_str().unwrap()).unwrap(),
        remaining
    );
    transfers
}

async fn transfer_set(
    dir: &Scratch,
    bin: &Path,
    source: &AppManifest,
    target: &AppManifest,
    root: &Path,
    source_root: Option<&Path>,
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
    let sealed_set = if let Some(source_root) = source_root {
        Some(interrupted_seal(dir, bin, source, source_root, &tickets).await)
    } else {
        None
    };
    for (name, ticket) in &tickets {
        let single;
        let (snapshot, receipt) = if let Some(set) = &sealed_set {
            (
                set[name]["snapshot"].as_str().unwrap(),
                set[name]["receipt"].as_str().unwrap(),
            )
        } else {
            single = success(
                cli(
                    dir,
                    bin,
                    source,
                    "migrate-inbox",
                    &["--component", name, "--seal-for", ticket],
                )
                .await,
            );
            let mut lines = single.lines();
            let snapshot = lines.next().unwrap().strip_prefix("snapshot ").unwrap();
            let receipt = lines.next().unwrap().strip_prefix("receipt ").unwrap();
            (snapshot, receipt)
        };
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
    transfer_set(&dir, &bin, &old, &next, &next_root, None).await;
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
    transfer_set(&dir, &bin, &next, &back, &back_root, Some(&next_root)).await;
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
