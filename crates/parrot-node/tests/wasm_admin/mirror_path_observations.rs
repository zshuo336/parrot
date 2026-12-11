// SPDX-License-Identifier: AGPL-3.0-only
use super::{
    mirror_generation::{deploy_and_observe, SOURCE, TARGET},
    mirror_ledger::{increment, ledger_manifest, start_ledger_node, wait_file},
    *,
};
use parrot_remote::mirror_control::{MirrorControl as C, MirrorPolicySpec};
use std::fs;

#[tokio::test]
async fn local_path_records_both_mailbox_incarnations() {
    if let Some(dir) = std::env::var_os("PARROT_TEST_PATH_SCOPE") {
        let dir = PathBuf::from(dir);
        let target = std::env::var_os("PARROT_TEST_PATH_TARGET").is_some();
        let mut args = vec![
            if target {
                "inspect-mirror-path-target"
            } else {
                "inspect-mirror-path"
            }
            .into(),
            "--directory".into(),
            dir.into_os_string(),
            "--scope".into(),
            std::env::var_os("PARROT_TEST_PATH_SCOPE_FILE").unwrap(),
        ];
        if let Some(source) = std::env::var_os("PARROT_TEST_PATH_SOURCE") {
            args.extend(["--source-directory".into(), source]);
        }
        // Libtest may have written its status prefix without a trailing newline.
        println!();
        parrot_app::cli::execute(args).await.unwrap();
        return;
    }
    exercise(true, Exit::Drain, None).await;
}
#[tokio::test]
async fn remote_path_records_actual_drain_replies() {
    exercise(false, Exit::Drain, None).await;
}
#[tokio::test]
async fn remote_path_lost_reply_preserves_dispatch_without_admission() {
    exercise(false, Exit::KillTarget, None).await;
}
#[tokio::test]
async fn target_records_drain_after_source_exits() {
    exercise(false, Exit::KillSource, None).await;
}

#[tokio::test]
#[ignore = "requires a previous target with path drain support in PARROT_TEST_PRE_ID_LEDGER"]
async fn previous_target_confirms_drain_without_a_mailbox_id() {
    let binary = std::env::var_os("PARROT_TEST_PRE_ID_LEDGER").expect("previous target required");
    exercise(
        false,
        Exit::Drain,
        Some((std::path::Path::new(&binary), false)),
    )
    .await;
}

#[tokio::test]
#[ignore = "requires PARROT_TEST_PRE_TARGET_PATH_LEDGER from the source-only journal release"]
async fn previous_mailbox_id_target_still_proves_the_original_mailbox() {
    let binary = std::env::var_os("PARROT_TEST_PRE_TARGET_PATH_LEDGER").unwrap();
    exercise(
        false,
        Exit::Drain,
        Some((std::path::Path::new(&binary), true)),
    )
    .await;
}

#[derive(PartialEq, Debug)]
enum Exit {
    Drain,
    KillTarget,
    KillSource,
}

async fn exercise(colocated: bool, exit: Exit, previous: Option<(&std::path::Path, bool)>) {
    let crash = exit != Exit::Drain;
    let temp = Temp::new();
    let dir = &temp.0;
    let issue = issue_credentials(&temp);
    issue(TARGET);
    issue(SOURCE);
    let client = RemoteActorSystem::new(
        RemoteConfig::tcp("operator.test", None).with_mtls(issue("operator.test"), []),
        Arc::new(Empty),
    )
    .unwrap();
    let (node, receipt_dir, shadow) = if colocated {
        (TARGET, dir.join("receipts"), "/user/ledger".to_string())
    } else {
        (
            SOURCE,
            dir.join(format!("{SOURCE}.mirror-receipts")),
            format!("parrot://{TARGET}/user/ledger"),
        )
    };
    fs::create_dir(&receipt_dir).unwrap();
    let target_dir = dir.join("receipts");
    fs::create_dir_all(&target_dir).unwrap();
    let (mut target, addr) = match previous {
        Some((binary, _)) => super::mirror_ledger::start_ledger_binary(dir, binary).await,
        None => start_ledger_node(dir).await,
    };
    client.start().await.unwrap();
    client.connect(&addr).await.unwrap();
    let mut source = if colocated {
        None
    } else {
        let (child, addr) = start_node(&temp, SOURCE, "tcp", Some(&addr)).await;
        client.connect(&addr).await.unwrap();
        Some(child)
    };
    let manifest = ledger_manifest();
    deploy_and_observe(&client, &manifest, &[node, TARGET, TARGET]).await;
    let owner = "path-journal-test".to_string();
    let session = client
        .control_mirror(
            node,
            C::Open {
                owner: owner.clone(),
            },
        )
        .await
        .unwrap()
        .session();
    let mut policy = MirrorPolicySpec::new("/user/reader", &shadow);
    policy.delivery_timeout_ms = 5000;
    client
        .control_mirror(
            node,
            C::Apply {
                session,
                revision: 1,
                policies: vec![policy.clone()],
            },
        )
        .await
        .unwrap();
    assert_eq!(increment(&client, node, "reader", 7).await, 7);
    let ledger = dir.join("ledger");
    tokio::time::timeout(Duration::from_secs(10), async {
        while fs::read_to_string(&ledger).unwrap() != "7\n" {
            tokio::time::sleep(Duration::from_millis(5)).await
        }
    })
    .await
    .unwrap();
    client.stop_component(TARGET, "/user/ledger").await.unwrap();
    let deployment = manifest
        .component("ledger")
        .unwrap()
        .deployment_with_limits(&manifest.version, &Default::default())
        .unwrap();
    client.deploy_component(TARGET, deployment).await.unwrap();
    assert_eq!(increment(&client, node, "reader", 7).await, 14);
    assert_eq!(increment(&client, node, "reader", 41).await, 55);
    wait_file(&dir.join("handling")).await;
    assert_eq!(fs::read_to_string(&ledger).unwrap(), "7\n7\n");
    let confirm = C::ConfirmLegacyAdmissions {
        session,
        owner,
        policies: vec![policy],
    };
    let scope = serde_json::json!({"source":node,"session":session,"source_prefix":"/user/reader","shadow_path":shadow});
    let file = dir.join("scope.json");
    fs::write(&file, serde_json::to_vec(&scope).unwrap()).unwrap();
    if crash {
        wait_target_fact(&target_dir, dir, &file, false).await;
    }
    if exit == Exit::KillTarget {
        target.kill().await.unwrap();
        target.wait().await.unwrap();
        assert!(client.control_mirror(node, confirm).await.is_err());
    } else if exit == Exit::KillSource {
        let mut child = source.take().unwrap();
        child.kill().await.unwrap();
        child.wait().await.unwrap();
        fs::write(dir.join("release"), []).unwrap();
        wait_target_fact(&target_dir, dir, &file, true).await;
        target.kill().await.unwrap();
        target.wait().await.unwrap();
        assert_eq!(fs::read_to_string(&ledger).unwrap(), "7\n7\n41\n");
    } else {
        fs::write(dir.join("release"), []).unwrap();
        client.control_mirror(node, confirm).await.unwrap();
        assert_eq!(fs::read_to_string(&ledger).unwrap(), "7\n7\n41\n");
        target.kill().await.unwrap();
        target.wait().await.unwrap();
    }
    if let Some(child) = source.as_mut() {
        child.kill().await.unwrap();
        child.wait().await.unwrap();
    }
    let report = inspect(&receipt_dir, &file, false, None).await.unwrap();
    let old_reader = std::env::var_os("PARROT_TEST_PRE_COMPACT_CLI");
    for pass in 0..2 {
        if let Some(old) = &old_reader {
            let out = tokio::process::Command::new(old)
                .arg("inspect-mirror-path")
                .arg("--directory")
                .arg(&receipt_dir)
                .arg("--scope")
                .arg(&file)
                .output()
                .await
                .unwrap();
            if pass == 0 {
                assert!(
                    out.status.success(),
                    "{}",
                    String::from_utf8_lossy(&out.stderr)
                );
                assert_eq!(
                    serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap(),
                    report
                );
            } else {
                assert!(!out.status.success());
                assert!(String::from_utf8_lossy(&out.stderr)
                    .contains("invalid mirror path journal record"));
            }
        }
        let sizes = if let Some(exe) = std::env::var_os("PARROT_TEST_COMPACT_CLI") {
            let out = tokio::process::Command::new(&exe)
                .arg("compact-mirror-path")
                .arg("--directory")
                .arg(&receipt_dir)
                .args(["--node", node])
                .output()
                .await
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()
        } else {
            let dir = receipt_dir.clone();
            let node = node.to_owned();
            let compacted = tokio::task::spawn_blocking(move || {
                parrot_remote::mirror_control::path_journal::compact(&dir, &node)
            })
            .await
            .unwrap()
            .unwrap();
            serde_json::to_value(compacted).unwrap()
        };
        assert_eq!(sizes["segments_replaced"], if pass == 0 { 1 } else { 0 });
        assert_eq!(
            inspect(&receipt_dir, &file, false, None).await.unwrap(),
            report
        );
        eprintln!("compact exit={exit:?} colocated={colocated} pass={pass} {sizes}");
    }
    assert_eq!(report["scope"], scope);
    for pass in 0..2 {
        let archived = if let Some(exe) = std::env::var_os("PARROT_TEST_ARCHIVE_CLI") {
            let out = tokio::process::Command::new(exe)
                .arg("archive-mirror-path")
                .arg("--directory")
                .arg(&receipt_dir)
                .args(["--node", node])
                .output()
                .await
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()
        } else {
            let dir = receipt_dir.clone();
            serde_json::to_value(
                tokio::task::spawn_blocking(move || {
                    parrot_remote::mirror_control::path_journal::archive_settled(&dir, node)
                })
                .await
                .unwrap()
                .unwrap(),
            )
            .unwrap()
        };
        assert_eq!(
            archived["archived_groups"],
            usize::from(!crash && pass == 0)
        );
        assert_eq!(archived["active_facts"].as_u64().unwrap() > 0, crash);
        assert_eq!(
            inspect(&receipt_dir, &file, false, None).await.unwrap(),
            report
        );
        eprintln!("archive {exit:?} colocated={colocated} pass={pass} {archived}");
    }
    let groups = report["groups"].as_object().unwrap();
    assert_eq!(groups.len(), 1);
    let group = groups.values().next().unwrap();
    assert_eq!(group["group_drained"], !crash);
    let mut rows = group["deliveries"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(cid, row)| (cid.parse::<u64>().unwrap(), row))
        .collect::<Vec<_>>();
    rows.sort_by_key(|(cid, _)| *cid);
    assert_eq!(rows.len(), 3);
    for ((_, row), v) in rows.iter().zip([7, 7, 41]) {
        use sha2::{Digest, Sha256};
        let bytes = parrot_api::message::serde_remote_serialize(&parrot_node::NInc(v)).unwrap();
        assert_eq!(row["payload_sha256"], hex::encode(Sha256::digest(bytes)));
        assert_eq!(row["type_key"], "bin:deploy::NInc#v1");
        let proved = !crash || v == 7;
        assert_eq!(row["admitted"], proved);
        assert_eq!(row["drained"], proved);
    }
    if previous.is_some_and(|(_, has_id)| !has_id) {
        assert!(rows.iter().all(|(_, row)| row["mailbox"].is_null()));
    } else {
        let mailbox = |i: usize| rows[i].1["mailbox"].as_str().unwrap();
        assert_ne!(mailbox(0), mailbox(1));
        if crash {
            assert!(rows[2].1["mailbox"].is_null());
        } else {
            assert_eq!(mailbox(1), mailbox(2));
        }
    }
    if previous.is_none() {
        let joint = inspect(&target_dir, &file, true, Some(&receipt_dir))
            .await
            .unwrap();
        super::mirror_target_journal::compact_twice(
            "compact-mirror-path-target",
            &target_dir,
            TARGET,
            "mirror-path-target-v1",
        )
        .await;
        assert_eq!(
            inspect(&target_dir, &file, true, Some(&receipt_dir))
                .await
                .unwrap(),
            joint
        );
        let id = groups.keys().next().unwrap();
        assert_eq!(joint["source"], report["groups"]);
        let target = &joint["target"][id];
        assert_eq!(target.as_object().unwrap().len(), 3);
        for (i, (cid, row)) in rows.iter().enumerate() {
            let cid = cid.to_string();
            let t = &target[&cid];
            assert_eq!(t["type_key"], row["type_key"]);
            assert_eq!(t["payload_sha256"], row["payload_sha256"]);
            assert!(t["mailbox"].is_string());
            assert_eq!(t["admitted"], true);
            let drained = exit != Exit::KillTarget || i < 2;
            assert_eq!(t["drained"], drained);
            assert_eq!(
                joint["reconciliation"][id][&cid],
                if drained {
                    "target_drained"
                } else {
                    "target_admitted"
                }
            );
        }
        assert_eq!(
            target[rows[1].0.to_string()]["mailbox"],
            target[rows[2].0.to_string()]["mailbox"]
        );
        for pass in 0..2 {
            let archived = if let Some(exe) = std::env::var_os("PARROT_TEST_ARCHIVE_CLI") {
                let out = tokio::process::Command::new(exe)
                    .arg("archive-mirror-path-target")
                    .arg("--directory")
                    .arg(&target_dir)
                    .args(["--node", TARGET])
                    .output()
                    .await
                    .unwrap();
                assert!(
                    out.status.success(),
                    "{}",
                    String::from_utf8_lossy(&out.stderr)
                );
                serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()
            } else {
                let dir = target_dir.clone();
                let r = tokio::task::spawn_blocking(move || {
                    parrot_remote::mirror_control::path_target::archive_drained(&dir, TARGET)
                })
                .await
                .unwrap()
                .unwrap();
                serde_json::to_value(r).unwrap()
            };
            let pending = u64::from(exit == Exit::KillTarget);
            assert_eq!(
                archived["archived_deliveries"],
                if pass == 0 { 3 - pending } else { 0 }
            );
            assert_eq!(archived["active_facts"], 2 * pending);
            assert_eq!(
                inspect(&target_dir, &file, true, Some(&receipt_dir))
                    .await
                    .unwrap(),
                joint
            );
            eprintln!("target archive {exit:?} colocated={colocated} pass={pass} {archived}");
        }
    } else {
        assert!(inspect(&target_dir, &file, true, None)
            .await
            .unwrap_err()
            .contains("expected an existing mirror-path-target-v1 journal"));
    }
    client.shutdown().await.unwrap();
    if previous.is_none() {
        let old = fs::read_to_string(&ledger).unwrap();
        let prior = inspect(&target_dir, &file, true, Some(&receipt_dir))
            .await
            .unwrap();
        fs::remove_file(dir.join("ready")).unwrap();
        let (mut restarted, addr) = start_ledger_node(dir).await;
        let operator = RemoteActorSystem::new(
            RemoteConfig::tcp("operator.test", None).with_mtls(issue("operator.test"), []),
            Arc::new(Empty),
        )
        .unwrap();
        operator.start().await.unwrap();
        operator.connect(&addr).await.unwrap();
        let deployment = manifest
            .component("ledger")
            .unwrap()
            .deployment_with_limits(&manifest.version, &Default::default())
            .unwrap();
        operator.deploy_component(TARGET, deployment).await.unwrap();
        assert_eq!(increment(&operator, TARGET, "ledger", 53).await, 53);
        restarted.kill().await.unwrap();
        restarted.wait().await.unwrap();
        assert_eq!(fs::read_to_string(&ledger).unwrap(), format!("{old}53\n"));
        assert_eq!(
            inspect(&target_dir, &file, true, Some(&receipt_dir))
                .await
                .unwrap(),
            prior
        );
        operator.shutdown().await.unwrap();
    }
    eprintln!(
        "colocated={colocated} exit={exit:?} group_drained={} deliveries=3 ledger={:?}",
        !crash,
        fs::read_to_string(ledger).unwrap()
    );
}

async fn inspect(
    dir: &std::path::Path,
    file: &std::path::Path,
    target: bool,
    source: Option<&std::path::Path>,
) -> Result<serde_json::Value, String> {
    let mut cmd = tokio::process::Command::new(std::env::current_exe().unwrap());
    cmd.args([
        "--exact",
        "mirror_path_observations::local_path_records_both_mailbox_incarnations",
        "--test-threads=1",
        "--nocapture",
    ])
    .env("PARROT_TEST_PATH_SCOPE", dir)
    .env("PARROT_TEST_PATH_SCOPE_FILE", file);
    if target {
        cmd.env("PARROT_TEST_PATH_TARGET", "1");
    }
    if let Some(source) = source {
        cmd.env("PARROT_TEST_PATH_SOURCE", source);
    }
    let out = cmd.output().await.unwrap();
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into_owned());
    }
    let text = String::from_utf8(out.stdout).unwrap();
    serde_json::from_str(text.lines().find(|s| s.starts_with('{')).unwrap())
        .map_err(|e| e.to_string())
}

// Observe an isolated snapshot to select the kill point. Final assertions
// always reopen the original WAL after the owning process has exited.
async fn wait_target_fact(
    target: &std::path::Path,
    dir: &std::path::Path,
    file: &std::path::Path,
    drained: bool,
) {
    let name = "mirror-path-target-v1";
    let snapshot = dir.join("snapshot");
    let dest = snapshot.join(name);
    fs::create_dir_all(&dest).unwrap();
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            for item in fs::read_dir(target.join(name)).unwrap() {
                let item = item.unwrap();
                fs::copy(item.path(), dest.join(item.file_name())).unwrap();
            }
            if let Ok(report) = inspect(&snapshot, file, true, None).await {
                if report["target"].as_object().unwrap().values().any(|group| {
                    let rows = group.as_object().unwrap();
                    rows.len() == 3
                        && rows
                            .values()
                            .all(|r| r["admitted"] == true && (!drained || r["drained"] == true))
                }) {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("target path journal did not reach crash boundary");
}
