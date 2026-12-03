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

pub(super) async fn compact_twice(command: &str, dir: &std::path::Path, node: &str, subdir: &str) {
    let size = || {
        fs::read_dir(dir.join(subdir))
            .unwrap()
            .map(Result::unwrap)
            .filter(|f| f.path().extension().is_some_and(|e| e == "log"))
            .map(|f| f.metadata().unwrap().len())
            .sum::<u64>()
    };
    let before = size();
    let mut after = before;
    for pass in 0..2 {
        let args: Vec<std::ffi::OsString> = vec![
            command.into(),
            "--directory".into(),
            dir.into(),
            "--node".into(),
            node.into(),
        ];
        if let Some(bin) = std::env::var_os("PARROT_TEST_RECEIPT_COMPACT_CLI") {
            let out = tokio::process::Command::new(bin)
                .args(args)
                .output()
                .await
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(report["bytes_before"], after);
            assert_eq!(report["bytes_after"], size());
            assert_eq!(report["segments_replaced"], if pass == 0 { 1 } else { 0 });
        } else {
            parrot_app::cli::execute(args).await.unwrap();
        }
        let current = size();
        if pass == 0 {
            assert!(current < before);
        } else {
            assert_eq!(current, after);
        }
        after = current;
    }
    eprintln!("{command} {node} segment_bytes={before}->{after}");
}

#[tokio::test]
async fn retired_target_restarts_with_exact_mailbox_receipt() {
    if let Some(root) = std::env::var_os("PARROT_TEST_TARGET_INSPECTION") {
        let root = PathBuf::from(root);
        parrot_app::cli::execute([
            "inspect-mirror-dispatch".into(),
            "--directory".into(),
            root.join(format!("{SOURCE}.mirror-receipts"))
                .into_os_string(),
            "--scope".into(),
            root.join("scope.json").into_os_string(),
        ])
        .await
        .unwrap();
        parrot_app::cli::execute([
            "inspect-mirror-target".into(),
            "--directory".into(),
            root.join("receipts").into_os_string(),
            "--scope".into(),
            root.join("scope.json").into_os_string(),
            "--source-directory".into(),
            root.join(format!("{SOURCE}.mirror-receipts"))
                .into_os_string(),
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
    let source_dir = dir.join(format!("{SOURCE}.mirror-receipts"));
    fs::create_dir(&source_dir).unwrap();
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
    if !retire {
        target.kill().await.unwrap();
        assert!(!target.wait().await.unwrap().success());
        // Observe the next append before closing the source worker. Inspection
        // below independently checks its identity, payload, and absence at the target.
        let dispatch = source_dir.join("mirror-dispatch-v1");
        let segment = fs::read_dir(dispatch)
            .expect("missing source dispatch journal")
            .map(|file| file.unwrap().path())
            .find(|p| p.extension().is_some_and(|ext| ext == "log"))
            .unwrap();
        let size = fs::metadata(&segment).unwrap().len();
        assert_eq!(increment(&client, SOURCE, "reader", 53).await, 108);
        tokio::time::timeout(Duration::from_secs(10), async {
            while fs::metadata(&segment).unwrap().len() == size {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("missing dispatch attempt after target exit");
    }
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
        target.kill().await.unwrap();
        assert!(!target.wait().await.unwrap().success());
    }
    source.kill().await.unwrap();
    assert!(!source.wait().await.unwrap().success());
    let ledger = fs::read_to_string(dir.join("ledger")).unwrap();
    assert_eq!(ledger, if retire { "7\n7\n41\n" } else { "7\n7\n" });
    use parrot_remote::mirror_control::target_journal::{inspect_dispatch, inspect_target};
    let observed = || {
        serde_json::json!([
            inspect_dispatch(&source_dir, slot, bound.clone()).unwrap(),
            inspect_target(&dir.join("receipts"), TARGET, slot, bound.clone()).unwrap(),
        ])
    };
    let original = observed();
    compact_twice(
        "compact-mirror-dispatch",
        &source_dir,
        SOURCE,
        "mirror-dispatch-v1",
    )
    .await;
    compact_twice(
        "compact-mirror-target",
        &dir.join("receipts"),
        TARGET,
        "mirror-target-v1",
    )
    .await;
    assert_eq!(observed(), original);
    for pass in 0..2 {
        for target_side in [true, false] {
            let target_dir = dir.join("receipts");
            let (command, owner, journal) = if target_side {
                ("archive-mirror-target", TARGET, &target_dir)
            } else {
                ("archive-mirror-dispatch", SOURCE, &source_dir)
            };
            let mut args: Vec<std::ffi::OsString> = vec![
                command.into(),
                "--directory".into(),
                journal.into(),
                "--node".into(),
                owner.into(),
            ];
            if !target_side {
                args.extend([
                    "--target-directory".into(),
                    target_dir.into_os_string(),
                    "--target-node".into(),
                    TARGET.into(),
                ]);
            }
            if let Some(cli) = std::env::var_os("PARROT_TEST_RECEIPT_ARCHIVE_CLI") {
                let out = tokio::process::Command::new(cli)
                    .args(args)
                    .output()
                    .await
                    .unwrap();
                assert!(
                    out.status.success(),
                    "{}",
                    String::from_utf8_lossy(&out.stderr)
                );
                let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
                assert_eq!(report["archived_slots"], u64::from(retire && pass == 0));
                let expected = match (target_side, retire) {
                    (true, true) => 7,
                    (true, false) => 6,
                    (false, true) => 3,
                    (false, false) => 4,
                };
                assert_eq!(report["active_facts"], if retire { 0 } else { expected });
                assert_eq!(
                    report["released_facts"],
                    if retire && pass == 0 { expected } else { 0 }
                );
                eprintln!("{command} retire={retire} pass={pass} {report}");
            } else {
                parrot_app::cli::execute(args).await.unwrap();
            }
            assert_eq!(observed(), original);
        }
    }
    fs::remove_file(dir.join("ready")).unwrap();
    let (mut replacement, addr) = start_ledger_node(dir).await;
    client.connect(&addr).await.unwrap();
    let (mut source, addr) = start_node(&temp, SOURCE, "tcp", Some(&addr)).await;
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
    source.kill().await.unwrap();
    assert!(!source.wait().await.unwrap().success());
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
    let mut reports = stdout
        .lines()
        .filter(|l| l.starts_with('{'))
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap());
    let source_report = reports.next().unwrap();
    let json = reports.next().unwrap();
    assert!(reports.next().is_none());
    assert_eq!(source_report["dispatches"], json["dispatches"]);
    let facts = &json["inspection"];
    assert_eq!(facts["retired"], retire);
    let deliveries = facts["deliveries"].as_object().unwrap();
    assert_eq!(deliveries.len(), 3);
    let dispatches = json["dispatches"].as_object().unwrap();
    let states = json["reconciliation"].as_object().unwrap();
    assert_eq!(dispatches.len(), if retire { 3 } else { 4 });
    assert_eq!(states.len(), dispatches.len());
    if !retire {
        let only = states
            .iter()
            .filter(|(_, v)| *v == "source_only")
            .collect::<Vec<_>>();
        assert_eq!(only.len(), 1);
        let wire = parrot_api::message::serde_remote_serialize(&parrot_node::NInc(53)).unwrap();
        assert_eq!(
            dispatches[only[0].0]["payload_sha256"],
            hex::encode(Sha256::digest(wire))
        );
    }
    let mut actual_hashes = Vec::new();
    for (cid, entry) in deliveries {
        assert_eq!(states[cid], "target_admitted");
        assert_eq!(dispatches[cid]["correlation"], entry["correlation"]);
        assert_eq!(dispatches[cid]["type_key"], entry["type_key"]);
        assert_eq!(dispatches[cid]["payload_sha256"], entry["payload_sha256"]);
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
    eprintln!("slot={slot:?} retired={retire} dispatches={} target_admitted=3 source_only={} ledger={ledger:?}", dispatches.len(), usize::from(!retire));
    client.shutdown().await.unwrap();
}
