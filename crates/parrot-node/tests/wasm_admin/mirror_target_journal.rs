// SPDX-License-Identifier: AGPL-3.0-only
use super::{
    mirror_generation::{deploy_and_observe, reconcile, SOURCE, TARGET},
    mirror_ledger::{increment, ledger_manifest, start_ledger_node, wait_file},
    *,
};
use parrot_app::orchestrator::{MirrorSupervisor, SystemClock};
use parrot_remote::{
    mirror,
    mirror_control::{MirrorControl as C, MirrorControlReply as R, MirrorTarget},
};
use sha2::{Digest, Sha256};
use std::fs;

#[tokio::test]
async fn retired_target_restarts_with_exact_mailbox_receipt() {
    if let Some(root) = std::env::var_os("PARROT_TEST_TARGET_INSPECTION") {
        let root = PathBuf::from(root);
        parrot_app::cli::execute([
            "inspect-mirror-target".into(),
            "--directory".into(),
            root.join("receipts").into_os_string(),
            "--scope".into(),
            root.join("scope.json").into_os_string(),
        ])
        .await
        .unwrap();
        return;
    }
    exercise(true).await;
}

#[tokio::test]
async fn blocked_target_restarts_with_admissions_and_open_responsibility() {
    exercise(false).await;
}

async fn exercise(retire: bool) {
    let temp = Temp::new();
    let dir = &temp.0;
    let issue = issue_credentials(&temp);
    issue(SOURCE);
    issue(TARGET);
    let client = RemoteActorSystem::new(
        RemoteConfig::tcp("operator.test", None).with_mtls(issue("operator.test"), []),
        Arc::new(Empty),
    )
    .unwrap();
    fs::create_dir(dir.join("receipts")).unwrap();
    let (mut target, target_addr) = start_ledger_node(dir).await;
    let (mut source, source_addr) = start_node(&temp, SOURCE, "tcp", Some(&target_addr)).await;
    client.start().await.unwrap();
    client.connect(&target_addr).await.unwrap();
    client.connect(&source_addr).await.unwrap();
    let manifest = ledger_manifest();
    let state = deploy_and_observe(&client, &manifest, &[SOURCE, TARGET, TARGET]).await;
    let journal = dir.join("journal");
    fs::create_dir(&journal).unwrap();
    let open = || {
        MirrorSupervisor::open(
            &journal,
            manifest.clone(),
            Arc::new(SystemClock),
            Default::default(),
        )
        .unwrap()
    };
    let mut controller = open();
    reconcile(&mut controller, &state, &client).await;
    let intent = controller.responsibilities()[SOURCE].clone();
    let (path, &slot) = intent
        .target_slots
        .as_ref()
        .unwrap()
        .first_key_value()
        .unwrap();
    let bound = MirrorTarget {
        source: SOURCE.into(),
        source_session: intent.session,
        address: mirror::parse_instance_shadow(path).unwrap(),
    };
    for (n, sum) in [(7, 7), (7, 14), (41, 55)] {
        assert_eq!(increment(&client, SOURCE, "reader", n).await, sum);
    }
    wait_file(&dir.join("handling")).await;
    assert_eq!(fs::read_to_string(dir.join("ledger")).unwrap(), "7\n7\n");
    let mut removed = manifest.clone();
    removed.mirrors.clear();
    controller.submit(removed).unwrap();
    drop(controller);
    assert_eq!(
        client
            .control_mirror(
                SOURCE,
                C::Close {
                    session: intent.session
                }
            )
            .await
            .unwrap(),
        R::Retired {
            session: intent.session
        }
    );
    if retire {
        fs::write(dir.join("release"), []).unwrap();
        assert_eq!(
            client
                .control_mirror(
                    TARGET,
                    C::RetireTarget {
                        session: slot,
                        target: bound.clone()
                    }
                )
                .await
                .unwrap(),
            R::Retired { session: slot }
        );
    }
    target.kill().await.unwrap();
    assert!(!target.wait().await.unwrap().success());
    let ledger = fs::read_to_string(dir.join("ledger")).unwrap();
    assert_eq!(ledger, if retire { "7\n7\n41\n" } else { "7\n7\n" });
    fs::remove_file(dir.join("ready")).unwrap();
    let (mut replacement, addr) = start_ledger_node(dir).await;
    client.connect(&addr).await.unwrap();
    let mut wrong = bound.clone();
    wrong.address.generation[0] ^= 1;
    assert!(client
        .control_mirror(
            TARGET,
            C::RetireTarget {
                session: slot,
                target: wrong
            }
        )
        .await
        .is_err());
    if retire {
        let mut controller = open();
        reconcile(&mut controller, &state, &client).await;
        assert!(controller.responsibilities().is_empty());
    } else {
        for _ in 0..2 {
            let mut controller = open();
            assert!(controller
                .reconcile_once(&state, &client)
                .await
                .unwrap_err()
                .contains("unknown target incarnation"));
            assert_eq!(
                controller.responsibilities()[SOURCE].target_slots,
                intent.target_slots
            );
        }
    }
    fs::write(dir.join("finish"), []).unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(20), replacement.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    assert_eq!(fs::read_to_string(dir.join("ledger")).unwrap(), ledger);
    fs::write(
        dir.join("scope.json"),
        serde_json::to_vec(&serde_json::json!({"slot":slot,"target":bound})).unwrap(),
    )
    .unwrap();
    let output = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "mirror_target_journal::retired_target_restarts_with_exact_mailbox_receipt",
            "--nocapture",
        ])
        .env("PARROT_TEST_TARGET_INSPECTION", dir)
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let json: serde_json::Value =
        serde_json::from_str(stdout.lines().find(|l| l.starts_with('{')).unwrap()).unwrap();
    let facts = &json["inspection"];
    assert_eq!(facts["retired"], retire);
    let deliveries = facts["deliveries"].as_object().unwrap();
    assert_eq!(deliveries.len(), 3);
    let mut actual_hashes = Vec::new();
    for (cid, entry) in deliveries {
        assert_eq!(
            entry["correlation"].as_u64().unwrap(),
            cid.parse::<u64>().unwrap()
        );
        assert_eq!(entry["admitted"], true);
        assert_eq!(entry["type_key"], "bin:deploy::NInc#v1");
        actual_hashes.push(entry["payload_sha256"].as_str().unwrap());
    }
    let mut expected_hashes = [7, 7, 41].map(|value| {
        let wire = parrot_api::message::serde_remote_serialize(&parrot_node::NInc(value)).unwrap();
        hex::encode(Sha256::digest(wire))
    });
    expected_hashes.sort();
    actual_hashes.sort();
    assert_eq!(actual_hashes, expected_hashes);
    eprintln!("slot={slot:?} retired={retire} distinct_deliveries=3 ledger={ledger:?}");
    client.shutdown().await.unwrap();
    source.kill().await.unwrap();
    source.wait().await.unwrap();
}
