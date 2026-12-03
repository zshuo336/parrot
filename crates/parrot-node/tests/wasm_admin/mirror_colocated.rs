// SPDX-License-Identifier: AGPL-3.0-only
use super::{
    mirror_generation::{deploy_and_observe, reconcile, TARGET},
    mirror_ledger::{increment, ledger_manifest, start_ledger_node, wait_file},
    *,
};
use parrot_app::orchestrator::{MirrorSupervisor, SystemClock};
use parrot_remote::mirror_control::{MirrorControl, MirrorControlReply};
use std::fs;

#[tokio::test]
async fn colocated_receipts_survive_exit_after_mailbox_drain() {
    recover_colocated(true).await;
}

#[tokio::test]
async fn colocated_receipts_survive_exit_with_blocked_handler() {
    recover_colocated(false).await;
}

async fn recover_colocated(drain: bool) {
    use parrot_remote::mirror_control::{
        target_journal::{inspect_dispatch, inspect_target},
        MirrorTarget,
    };
    use sha2::{Digest, Sha256};
    let temp = Temp::new();
    let dir = &temp.0;
    let receipts = dir.join("receipts");
    fs::create_dir(&receipts).unwrap();
    let issue = issue_credentials(&temp);
    issue(TARGET);
    let client = RemoteActorSystem::new(
        RemoteConfig::tcp("operator.test", None).with_mtls(issue("operator.test"), []),
        Arc::new(Empty),
    )
    .unwrap();
    let (mut node, addr) = start_ledger_node(dir).await;
    client.start().await.unwrap();
    client.connect(&addr).await.unwrap();
    let manifest = ledger_manifest();
    let observed = deploy_and_observe(&client, &manifest, &[TARGET; 3]).await;
    let controller_dir = dir.join("controller");
    fs::create_dir(&controller_dir).unwrap();
    let open = || {
        MirrorSupervisor::open(
            &controller_dir,
            manifest.clone(),
            Arc::new(SystemClock),
            Default::default(),
        )
        .unwrap()
    };
    let mut controller = open();
    reconcile(&mut controller, &observed, &client).await;
    let intent = controller.responsibilities()[TARGET].clone();
    let (path, &slot) = intent
        .target_slots
        .as_ref()
        .unwrap()
        .first_key_value()
        .unwrap();
    let scope = MirrorTarget {
        source: TARGET.into(),
        source_session: intent.session,
        address: parrot_remote::mirror::parse_instance_shadow(path).unwrap(),
    };
    for (value, sum) in [(7, 7), (7, 14), (41, 55)] {
        assert_eq!(increment(&client, TARGET, "reader", value).await, sum);
    }
    wait_file(&dir.join("handling")).await;
    assert_eq!(fs::read_to_string(dir.join("ledger")).unwrap(), "7\n7\n");
    let mut removed = manifest.clone();
    removed.mirrors.clear();
    controller.submit(removed).unwrap();
    drop(controller);
    if drain {
        fs::write(dir.join("release"), []).unwrap();
        assert_eq!(
            client
                .control_mirror(
                    TARGET,
                    MirrorControl::RetireTarget {
                        session: slot,
                        target: scope.clone(),
                    }
                )
                .await
                .unwrap(),
            MirrorControlReply::Retired { session: slot }
        );
    }
    assert_eq!(
        client
            .control_mirror(
                TARGET,
                MirrorControl::Close {
                    session: intent.session
                }
            )
            .await
            .unwrap(),
        MirrorControlReply::Retired {
            session: intent.session
        }
    );
    node.kill().await.unwrap();
    assert!(!node.wait().await.unwrap().success());
    fs::remove_file(dir.join("ready")).unwrap();
    let (mut replacement, addr) = start_ledger_node(dir).await;
    client.connect(&addr).await.unwrap();
    if drain {
        let mut controller = open();
        reconcile(&mut controller, &observed, &client).await;
        assert!(controller.responsibilities().is_empty());
    } else {
        for _ in 0..2 {
            let mut controller = open();
            assert!(controller
                .reconcile_once(&observed, &client)
                .await
                .unwrap_err()
                .contains("unknown target incarnation"));
            assert_eq!(
                controller.responsibilities()[TARGET].target_slots,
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
    let ledger = fs::read_to_string(dir.join("ledger")).unwrap();
    assert_eq!(ledger, if drain { "7\n7\n41\n" } else { "7\n7\n" });
    let dispatch = inspect_dispatch(&receipts, slot, scope.clone()).unwrap();
    let target = inspect_target(&receipts, TARGET, slot, scope.clone()).unwrap();
    assert_eq!(dispatch.len(), 3, "missing colocated dispatch identities");
    assert_eq!(
        target.deliveries.len(),
        3,
        "missing colocated target intents"
    );
    assert_eq!(target.retired, drain);
    let mut amounts = Vec::new();
    for (cid, delivery) in &target.deliveries {
        let source = &dispatch[cid];
        assert_eq!(source.correlation, *cid);
        assert_eq!(delivery.correlation, *cid);
        assert_eq!(source.type_key, "bin:deploy::NInc#v1");
        assert_eq!(delivery.type_key, source.type_key);
        assert_eq!(delivery.payload_sha256, source.payload_sha256);
        let amount = [7, 41]
            .into_iter()
            .find(|v| {
                let wire =
                    parrot_api::message::serde_remote_serialize(&parrot_node::NInc(*v)).unwrap();
                hex::encode(Sha256::digest(wire)) == source.payload_sha256
            })
            .expect("unexpected payload");
        if drain || amount == 7 {
            assert!(
                delivery.admitted,
                "earlier messages and drained deliveries have an admission receipt"
            );
        }
        amounts.push(amount);
    }
    amounts.sort();
    assert_eq!(amounts, [7, 7, 41]);
    let admitted = target.deliveries.values().filter(|d| d.admitted).count();
    eprintln!("colocated dispatches=3 target_intents=3 admitted={admitted} retired={drain} ledger={ledger:?}");
    let mut wrong = scope;
    wrong.address.generation[0] ^= 1;
    assert!(inspect_dispatch(&receipts, slot, wrong.clone())
        .unwrap()
        .is_empty());
    let inspection = inspect_target(&receipts, TARGET, slot, wrong).unwrap();
    assert!(inspection.deliveries.is_empty() && !inspection.retired);
    client.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn colocated_mirror_owns_admitted_work_and_only_the_original_instance() {
    let temp = Temp::new();
    let dir = &temp.0;
    let issue = issue_credentials(&temp);
    issue(TARGET);
    let client = RemoteActorSystem::new(
        RemoteConfig::tcp("operator.test", None).with_mtls(issue("operator.test"), []),
        Arc::new(Empty),
    )
    .unwrap();
    let (mut node, address) = start_ledger_node(dir).await;
    client.start().await.unwrap();
    client.connect(&address).await.unwrap();
    let manifest = ledger_manifest();
    let mut state = deploy_and_observe(&client, &manifest, &[TARGET; 3]).await;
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
    let session = controller.responsibilities()[TARGET].session;
    assert_eq!(increment(&client, TARGET, "reader", 37).await, 37);
    assert_eq!(increment(&client, TARGET, "reader", 41).await, 78);
    wait_file(&dir.join("handling")).await;
    let mut next = manifest.clone();
    next.mirrors.clear();
    controller.submit(next).unwrap();
    {
        let close = controller.reconcile_once(&state, &client);
        tokio::pin!(close);
        let retired = async {
            loop {
                if client
                    .control_mirror(TARGET, MirrorControl::Status { session })
                    .await
                    .unwrap()
                    == (MirrorControlReply::Retired { session })
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::select! {
                result = &mut close => { result.unwrap(); },
                () = retired => { let _ = tokio::time::timeout(Duration::from_millis(100), &mut close).await; }
            }
        }).await.unwrap();
    }
    drop(controller);
    let mut controller = open();
    let ledger = dir.join("ledger");
    let pending = controller.responsibilities().len();
    let blocked = fs::read_to_string(&ledger).unwrap();
    eprintln!("blocked ledger={blocked:?} pending={pending}");
    assert_eq!(blocked, "37\n");
    assert_eq!(pending, 1, "local mirror forgot its executing handler");
    assert_eq!(increment(&client, TARGET, "neighbor", 7).await, 7);
    fs::write(dir.join("release"), []).unwrap();
    reconcile(&mut controller, &state, &client).await;
    assert!(controller.responsibilities().is_empty());
    assert_eq!(fs::read_to_string(&ledger).unwrap(), "37\n41\n");

    controller.submit(manifest.clone()).unwrap();
    reconcile(&mut controller, &state, &client).await;
    let previous = controller.responsibilities()[TARGET].clone();
    let expected = manifest
        .component("ledger")
        .unwrap()
        .deployment_with_limits(&manifest.version, &Default::default())
        .unwrap();
    let peer = client.component_peer(TARGET).unwrap();
    let original = peer
        .resolve_instance(expected.clone(), "/user/ledger")
        .await
        .unwrap();
    client.stop_component(TARGET, "/user/ledger").await.unwrap();
    peer.deploy(expected.clone()).await.unwrap();
    let replacement = peer
        .resolve_instance(expected, "/user/ledger")
        .await
        .unwrap();
    assert_ne!(original.generation, replacement.generation);
    assert_eq!(increment(&client, TARGET, "reader", 47).await, 125);
    state.components.insert(
        "ledger".into(),
        client
            .component_status(TARGET, "/user/ledger")
            .await
            .unwrap(),
    );
    reconcile(&mut controller, &state, &client).await;
    let current = &controller.responsibilities()[TARGET];
    assert_ne!(current.session, previous.session);
    assert_eq!(
        parrot_remote::mirror::parse_instance_shadow(&current.policies[0].shadow_path),
        Some(replacement)
    );
    assert_eq!(increment(&client, TARGET, "reader", 53).await, 178);
    tokio::time::timeout(Duration::from_secs(10), async {
        while !fs::read_to_string(&ledger).unwrap().ends_with("53\n") {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    fs::write(dir.join("finish"), []).unwrap();
    assert!(tokio::time::timeout(Duration::from_secs(30), node.wait())
        .await
        .unwrap()
        .unwrap()
        .success());
    let final_ledger = fs::read_to_string(&ledger).unwrap();
    eprintln!("target exited ledger={final_ledger:?}");
    assert_eq!(final_ledger, "37\n41\n53\n");
    client.shutdown().await.unwrap();
}
