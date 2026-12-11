// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_remote::durable::{DurableOutbox, InboxLimits, OutboxConfig, TransactionalInbox};
use std::path::{Path, PathBuf};

async fn migrate(binary: &Path, dir: &Scratch, manifest: &AppManifest) -> std::process::Output {
    transfer_command(binary, dir, manifest, &[]).await
}

pub(super) async fn transfer_command(
    binary: &Path,
    dir: &Scratch,
    manifest: &AppManifest,
    flags: &[&str],
) -> std::process::Output {
    std::fs::write(dir.0.join("target.toml"), manifest.to_toml().unwrap()).unwrap();
    let mut cmd = tokio::process::Command::new(binary);
    for (key, _) in
        std::env::vars_os().filter(|(key, _)| key.to_string_lossy().starts_with("PARROT_"))
    {
        cmd.env_remove(key);
    }
    tokio::time::timeout(
        Duration::from_secs(15),
        cmd.current_dir(&dir.0)
            .kill_on_drop(true)
            .args([
                "migrate-inbox",
                "--manifest",
                "target.toml",
                "--component",
                "orders",
            ])
            .args(flags)
            .output(),
    )
    .await
    .unwrap()
    .unwrap()
}

pub(super) fn success(output: std::process::Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[tokio::test]
#[ignore = "requires versioned_inbox and the previous parrot-app binary"]
async fn sealed_state_moves_to_new_storage_and_back_to_the_previous_binary() {
    let new_bin = PathBuf::from(std::env::var_os("VERSIONED_INBOX_EXAMPLE").unwrap());
    let old_bin = PathBuf::from(std::env::var_os("PARROT_TEST_LEGACY_COUNTER_RUNNER").unwrap());
    let dir = Scratch::new();
    let wal = Scratch::new();
    let ca = pki::Pki::new();
    let node = "warehouse.test";
    let path = "/user/orders";
    let mut old = inbox_manifest(&dir, "parrot.counter.v1");
    provision(&dir, &mut old, node, ca.node(node));
    let (mut process, addr) = launch_binary(&dir, &old, &old_bin).await;
    old.config_overlay.as_mut().unwrap()["remote"]["node"]
        .as_table_mut()
        .unwrap()
        .insert("bind".into(), addr.to_string().into());
    let volume = std::env::var_os("PARROT_TEST_INBOX_SECOND_VOLUME");
    let target = tempfile::tempdir_in(volume.as_ref().map(Path::new).unwrap_or(&dir.0)).unwrap();
    #[cfg(unix)]
    if volume.is_some() {
        use std::os::unix::fs::MetadataExt;
        assert_ne!(
            std::fs::metadata(target.path()).unwrap().dev(),
            std::fs::metadata(&dir.0).unwrap().dev()
        );
    }
    let mut new = old.clone();
    new.version = "2.0.0".into();
    let config = new.components[0].config.as_mut().unwrap();
    config.insert("handler".into(), "example.counter.v2".into());
    config.insert("directory".into(), target.path().to_str().unwrap().into());
    let sender = RemoteActorSystem::new(
        RemoteConfig::tcp("writer.test", None).with_mtls(ca.node("writer.test"), []),
        Arc::new(Empty),
    )
    .unwrap();
    sender.start().await.unwrap();
    let mut out = DurableOutbox::open(
        &wal.0,
        &sender,
        NodeAddr::tcp(node, addr),
        path,
        "stable",
        OutboxConfig {
            transactional: true,
            retry_min: Duration::from_millis(20),
            retry_max: Duration::from_millis(100),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    send(&out, 11, 1).await;
    let prepared = success(transfer_command(&new_bin, &dir, &new, &["--prepare"]).await);
    let ticket = prepared.trim().strip_prefix("ticket ").unwrap();
    assert_eq!(
        success(transfer_command(&new_bin, &dir, &new, &["--prepare"]).await),
        prepared
    );
    let active = transfer_command(&new_bin, &dir, &old, &["--seal-for", ticket]).await;
    assert!(
        !active.status.success() && String::from_utf8_lossy(&active.stderr).contains("owner lock")
    );
    stop(&mut process).await;
    let returned = dir.0.join("returned");
    std::fs::create_dir(&returned).unwrap();
    let mut rollback = old.clone();
    rollback.components[0]
        .config
        .as_mut()
        .unwrap()
        .insert("directory".into(), returned.to_str().unwrap().into());
    let prepared_back = success(transfer_command(&new_bin, &dir, &rollback, &["--prepare"]).await);
    let back_ticket = prepared_back.trim().strip_prefix("ticket ").unwrap();

    for (source, dest, ticket, staging, revision) in [
        (&old, &new, ticket, target.path(), 1),
        (&new, &rollback, back_ticket, returned.as_path(), 2),
    ] {
        let sealed =
            success(transfer_command(&new_bin, &dir, source, &["--seal-for", ticket]).await);
        assert_eq!(
            success(transfer_command(&new_bin, &dir, source, &["--seal-for", ticket]).await),
            sealed
        );
        let mut lines = sealed.lines();
        let snapshot = lines.next().unwrap().strip_prefix("snapshot ").unwrap();
        let receipt = lines.next().unwrap().strip_prefix("receipt ").unwrap();
        let copy = staging.join("transport.snapshot");
        std::fs::copy(snapshot, &copy).unwrap();
        let flags = ["--receive", copy.to_str().unwrap(), "--receipt", receipt];
        if revision == 1 {
            let misplaced = transfer_command(&new_bin, &dir, &rollback, &flags).await;
            assert!(
                !misplaced.status.success()
                    && String::from_utf8_lossy(&misplaced.stderr).contains("ticket does not match")
            );
            let refused = TransactionalInbox::open(
                dir.0.join("inbox"),
                node,
                path,
                Bytes::new(),
                InboxLimits::default(),
                |_, _| unreachable!(),
            )
            .await;
            assert!(refused
                .err()
                .unwrap()
                .to_string()
                .contains("missing committed snapshot"));
        }
        for _ in 0..2 {
            assert!(
                success(transfer_command(&new_bin, &dir, dest, &flags).await)
                    .contains(&format!("delivery revision {revision}"))
            );
        }
        let (mut running, _) =
            launch_binary(&dir, dest, if revision == 1 { &new_bin } else { &old_bin }).await;
        send(&out, if revision == 1 { 31 } else { 5 }, revision + 1).await;
        stop(&mut running).await;
        assert!(
            success(transfer_command(&new_bin, &dir, dest, &flags).await)
                .contains(&format!("delivery revision {revision}"))
        );
    }
    let mut recovered = crate::application_inbox::InboxHandler::named("parrot.counter.v1")
        .unwrap()
        .open(&returned, node, path)
        .await
        .unwrap();
    let view = recovered.handle().snapshot();
    assert_eq!((view.revision, view.streams), (3, 1));
    assert_eq!(view.state.as_ref(), 47u64.to_le_bytes());
    recovered.close().await.unwrap();
    out.close().await.unwrap();
    sender.shutdown().await.unwrap();
}

pub(super) async fn send(out: &DurableOutbox, delta: u64, sequence: u64) {
    let handle = out.handle();
    assert_eq!(
        handle
            .enqueue(
                "bin:deploy::NInc#v1",
                &parrot_api::message::serde_remote_serialize(&delta).unwrap()
            )
            .await
            .unwrap(),
        sequence
    );
    tokio::time::timeout(Duration::from_secs(15), handle.wait_acked(sequence))
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
#[ignore = "requires VERSIONED_INBOX_EXAMPLE and PARROT_TEST_LEGACY_COUNTER_RUNNER"]
async fn previous_executable_recovers_latest_state_after_manifest_rollback() {
    let new_bin = PathBuf::from(std::env::var_os("VERSIONED_INBOX_EXAMPLE").unwrap());
    let old_bin = PathBuf::from(
        std::env::var_os("PARROT_TEST_LEGACY_COUNTER_RUNNER").expect(
            "set PARROT_TEST_LEGACY_COUNTER_RUNNER to a separately built previous parrot-app",
        ),
    );
    let dir = Scratch::new();
    let wal = Scratch::new();
    let ca = pki::Pki::new();
    let node = "warehouse.test";
    let path = "/user/orders";
    let mut old = inbox_manifest(&dir, "parrot.counter.v1");
    provision(&dir, &mut old, node, ca.node(node));
    let missing = migrate(&new_bin, &dir, &old).await;
    assert!(!missing.status.success());
    assert!(!dir.0.join("inbox").exists());
    let (mut running, addr) = launch_binary(&dir, &old, &old_bin).await;
    old.config_overlay.as_mut().unwrap()["remote"]["node"]
        .as_table_mut()
        .unwrap()
        .insert("bind".into(), addr.to_string().into());
    let mut new = old.clone();
    new.version = "2.0.0".into();
    new.components[0]
        .config
        .as_mut()
        .unwrap()
        .insert("handler".into(), "example.counter.v2".into());
    let sender = RemoteActorSystem::new(
        RemoteConfig::tcp("writer.test", None).with_mtls(ca.node("writer.test"), []),
        Arc::new(Empty),
    )
    .unwrap();
    sender.start().await.unwrap();
    let mut out = DurableOutbox::open(
        &wal.0,
        &sender,
        NodeAddr::tcp(node, addr),
        path,
        "stable",
        OutboxConfig {
            transactional: true,
            retry_min: Duration::from_millis(20),
            retry_max: Duration::from_millis(100),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    send(&out, 7, 1).await;
    let locked = migrate(&new_bin, &dir, &new).await;
    assert!(
        !locked.status.success() && String::from_utf8_lossy(&locked.stderr).contains("owner lock")
    );
    stop(&mut running).await;
    let mut wrong_binding = new.clone();
    wrong_binding.config_overlay.as_mut().unwrap()["remote"]["node"]
        .as_table_mut()
        .unwrap()
        .insert("node_id".into(), "other.test".into());
    let wrong = migrate(&new_bin, &dir, &wrong_binding).await;
    assert!(
        !wrong.status.success()
            && String::from_utf8_lossy(&wrong.stderr).contains("binding mismatch")
    );

    let (mut running, _) = launch_binary(&dir, &new, &new_bin).await;
    send(&out, 10, 2).await;
    stop(&mut running).await;
    for _ in 0..2 {
        let result = migrate(&new_bin, &dir, &old).await;
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(String::from_utf8_lossy(&result.stdout).contains("delivery revision 2"));
    }
    let (mut original, _) = launch_binary(&dir, &old, &old_bin).await;
    send(&out, 5, 3).await;
    stop(&mut original).await;
    let mut checked = crate::application_inbox::InboxHandler::named("parrot.counter.v1")
        .unwrap()
        .open(&dir.0.join("inbox"), node, path)
        .await
        .unwrap();
    assert_eq!(
        checked.handle().snapshot().state.as_ref(),
        22u64.to_le_bytes()
    );
    checked.close().await.unwrap();
    let (mut running, _) = launch_binary(&dir, &new, &new_bin).await;
    send(&out, u64::MAX, 4).await;
    stop(&mut running).await;
    let snapshot = dir.0.join("inbox/inbox.state");
    let before = std::fs::read(&snapshot).unwrap();
    let rejected = migrate(&new_bin, &dir, &old).await;
    assert!(
        !rejected.status.success()
            && String::from_utf8_lossy(&rejected.stderr).contains("exceeds counter v1 range")
    );
    assert_eq!(before, std::fs::read(snapshot).unwrap());
    let (mut running, _) = launch_binary(&dir, &new, &new_bin).await;
    send(&out, 1, 5).await;
    stop(&mut running).await;
    out.close().await.unwrap();
    sender.shutdown().await.unwrap();
    let mut raw = TransactionalInbox::open(
        dir.0.join("inbox"),
        node,
        path,
        Bytes::new(),
        InboxLimits::default(),
        |_, _| Err("unexpected pending message".into()),
    )
    .await
    .unwrap();
    let view = raw.handle().snapshot();
    assert_eq!((view.revision, view.streams), (5, 1));
    assert_eq!(
        view.state.strip_prefix(b"CNT2".as_slice()).unwrap(),
        (u128::from(u64::MAX) + 23).to_le_bytes()
    );
    raw.close().await.unwrap();
}
