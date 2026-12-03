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
        parrot_app::cli::execute([
            "inspect-mirror-path".into(),
            "--directory".into(),
            dir.into_os_string(),
            "--scope".into(),
            std::env::var_os("PARROT_TEST_PATH_SCOPE_FILE").unwrap(),
        ])
        .await
        .unwrap();
        return;
    }
    exercise(true, false, None).await;
}
#[tokio::test]
async fn remote_path_records_actual_drain_replies() {
    exercise(false, false, None).await;
}
#[tokio::test]
async fn remote_path_lost_reply_preserves_dispatch_without_admission() {
    exercise(false, true, None).await;
}

#[tokio::test]
#[ignore = "requires a previous target with path drain support in PARROT_TEST_PRE_ID_LEDGER"]
async fn previous_target_confirms_drain_without_a_mailbox_id() {
    let binary = std::env::var_os("PARROT_TEST_PRE_ID_LEDGER").expect("previous target required");
    exercise(false, false, Some(std::path::Path::new(&binary))).await;
}

async fn exercise(colocated: bool, crash: bool, previous: Option<&std::path::Path>) {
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
    let (mut target, addr) = match previous {
        Some(binary) => super::mirror_ledger::start_ledger_binary(dir, binary).await,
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
    if crash {
        target.kill().await.unwrap();
        target.wait().await.unwrap();
        assert!(client.control_mirror(node, confirm).await.is_err());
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
    let scope = serde_json::json!({"source":node,"session":session,"source_prefix":"/user/reader","shadow_path":shadow});
    let file = dir.join("scope.json");
    fs::write(&file, serde_json::to_vec(&scope).unwrap()).unwrap();
    let out = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "mirror_path_observations::local_path_records_both_mailbox_incarnations",
            "--nocapture",
        ])
        .env("PARROT_TEST_PATH_SCOPE", &receipt_dir)
        .env("PARROT_TEST_PATH_SCOPE_FILE", &file)
        .output()
        .await
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    let report: serde_json::Value =
        serde_json::from_str(stdout.lines().find(|line| line.starts_with('{')).unwrap()).unwrap();
    assert_eq!(report["scope"], scope);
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
    if previous.is_some() {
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
    eprintln!(
        "colocated={colocated} crash={crash} group_drained={} deliveries=3 ledger={:?}",
        !crash,
        fs::read_to_string(ledger).unwrap()
    );
    client.shutdown().await.unwrap();
}
