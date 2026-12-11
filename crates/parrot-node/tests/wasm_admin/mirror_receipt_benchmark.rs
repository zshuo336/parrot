// SPDX-License-Identifier: AGPL-3.0-only
use super::{
    mirror_generation::{deploy_and_observe, SOURCE, TARGET},
    mirror_ledger::{increment, ledger_manifest, start_ledger_node},
    *,
};
use parrot_remote::mirror_control::{
    path_journal::{inspect_path, PathScope},
    path_target, MirrorControl as C, MirrorControlReply as R, MirrorPolicySpec,
};
use sha2::{Digest, Sha256};
use std::{fs, path::Path, time::Instant};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "paired Linux disk measurement; set PARROT_TEST_RECEIPT_BENCH_DIR"]
async fn mirrored_ledger_latency_and_throughput() {
    let parent = std::env::var_os("PARROT_TEST_RECEIPT_BENCH_DIR").expect("measurement directory");
    for round in 0..4 {
        for durable in [round % 2 == 0, round % 2 != 0] {
            measure(Path::new(&parent), round, durable).await;
        }
    }
}

async fn measure(parent: &Path, round: usize, durable: bool) {
    let temp = Temp(tempfile::tempdir_in(parent).unwrap().keep());
    let dir = &temp.0;
    let issue = issue_credentials(&temp);
    issue(SOURCE);
    issue(TARGET);
    let client = RemoteActorSystem::new(
        RemoteConfig::tcp("operator.test", None).with_mtls(issue("operator.test"), []),
        Arc::new(Empty),
    )
    .unwrap();
    let source_dir = dir.join(format!("{SOURCE}.mirror-receipts"));
    let target_dir = dir.join("receipts");
    if durable {
        fs::create_dir(&source_dir).unwrap();
        fs::create_dir(&target_dir).unwrap();
    }
    let (mut target, addr) = start_ledger_node(dir).await;
    client.start().await.unwrap();
    client.connect(&addr).await.unwrap();
    let (mut source, addr) = start_node(&temp, SOURCE, "tcp", Some(&addr)).await;
    client.connect(&addr).await.unwrap();
    deploy_and_observe(&client, &ledger_manifest(), &[SOURCE, TARGET, TARGET]).await;

    let shadow = format!("parrot://{TARGET}/user/ledger");
    let mut policy = MirrorPolicySpec::new("/user/reader", &shadow);
    policy.delivery_timeout_ms = 5000;
    let mut total = 0;
    let mut ledger = Vec::new();
    let mut scopes = Vec::new();
    let mut samples = Vec::new();
    for (batch, count) in [1, 1, 1, 1, 1, 8].into_iter().enumerate() {
        let owner = format!("bench-{batch}");
        let session = client
            .control_mirror(
                SOURCE,
                C::Open {
                    owner: owner.clone(),
                },
            )
            .await
            .unwrap()
            .session();
        client
            .control_mirror(
                SOURCE,
                C::Apply {
                    session,
                    revision: 1,
                    policies: vec![policy.clone()],
                },
            )
            .await
            .unwrap();
        let mut replies = Vec::with_capacity(count);
        let first = ledger.len();
        let start = Instant::now();
        for _ in 0..count {
            let amount = 1001 + ledger.len() as u64;
            total += amount;
            let sent = Instant::now();
            assert_eq!(increment(&client, SOURCE, "reader", amount).await, total);
            replies.push(sent.elapsed().as_nanos() as u64);
            ledger.push(amount);
        }
        let confirmed = client
            .control_mirror(
                SOURCE,
                C::ConfirmLegacyAdmissions {
                    session,
                    owner,
                    policies: vec![policy.clone()],
                },
            )
            .await
            .unwrap();
        let elapsed = start.elapsed().as_nanos() as u64;
        assert_eq!(
            confirmed,
            R::LegacyAdmissions {
                session,
                applied: true
            }
        );
        let actual = fs::read_to_string(dir.join("ledger"))
            .unwrap()
            .lines()
            .map(|l| l.parse::<u64>().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(actual, ledger);
        client
            .control_mirror(SOURCE, C::Close { session })
            .await
            .unwrap();
        scopes.push((
            PathScope {
                source: SOURCE.into(),
                session,
                source_prefix: "/user/reader".into(),
                shadow_path: shadow.clone(),
            },
            first..ledger.len(),
        ));
        if batch > 0 {
            samples.push(serde_json::json!({"round":round,"durable":durable,"batch":batch,"messages":count,"primary_reply_ns":replies,"confirmed_ns":elapsed}));
        }
    }
    fs::write(dir.join("finish"), []).unwrap();
    assert!(target.wait().await.unwrap().success());
    source.kill().await.unwrap();
    source.wait().await.unwrap();
    client.shutdown().await.unwrap();
    if durable {
        for (scope, range) in scopes {
            let groups = inspect_path(&source_dir, &scope).unwrap();
            let targets = path_target::inspect(&target_dir, &scope).unwrap();
            assert_eq!((groups.len(), targets.len()), (1, 1));
            let (group, history) = groups.iter().next().unwrap();
            let observed = &targets[group];
            assert!(history.group_drained);
            assert_eq!(history.deliveries.len(), range.len());
            assert_eq!(observed.len(), range.len());
            let mut hashes = Vec::new();
            for (cid, src) in &history.deliveries {
                let tgt = &observed[cid];
                assert!(src.admitted && src.drained && tgt.admitted && tgt.drained);
                assert!(src.mailbox.is_some());
                assert_eq!(
                    (src.mailbox, &src.type_key, &src.payload_sha256),
                    (tgt.mailbox, &tgt.type_key, &tgt.payload_sha256)
                );
                hashes.push(src.payload_sha256.clone());
            }
            let mut expected = ledger[range]
                .iter()
                .map(|n| {
                    let wire = parrot_api::message::serde_remote_serialize(&parrot_node::NInc(*n))
                        .unwrap();
                    hex::encode(Sha256::digest(wire))
                })
                .collect::<Vec<_>>();
            expected.sort();
            hashes.sort();
            assert_eq!(hashes, expected);
        }
    } else {
        assert!(!source_dir.exists() && !target_dir.exists());
    }
    for sample in samples {
        eprintln!("BUSINESS_SAMPLE {sample}");
    }
}
