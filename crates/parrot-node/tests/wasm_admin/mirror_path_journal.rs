// SPDX-License-Identifier: AGPL-3.0-only
use super::{
    mirror_generation::{deploy_and_observe, reconcile, SOURCE, TARGET},
    mirror_ledger::{increment, ledger_manifest, start_ledger_node, wait_file},
    *,
};
use parrot_app::orchestrator::{
    mirror::MirrorIntentPhase, DesiredStateStore, FileStateStore, MirrorSupervisor, SystemClock,
};
use parrot_remote::mirror_control::{MirrorControl, MirrorControlReply};
use std::fs;

#[tokio::test]
async fn unused_remote_path_migrates_and_delivers_to_an_instance() {
    recover(false, false, false).await;
}
#[tokio::test]
async fn used_remote_path_keeps_the_original_responsibility() {
    recover(false, true, false).await;
}
#[tokio::test]
async fn used_colocated_path_waits_for_its_original_mailbox() {
    recover(true, true, false).await;
}
#[tokio::test]
async fn replaced_colocated_path_never_waits_on_the_new_mailbox() {
    recover(true, true, true).await;
}

async fn recover(colocated: bool, used: bool, empty_map: bool) {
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
    let (mut target, addr) = start_ledger_node(dir).await;
    client.start().await.unwrap();
    client.connect(&addr).await.unwrap();
    let (node, mut source) = if colocated {
        (TARGET, None)
    } else {
        let (child, source_addr) = start_node(&temp, SOURCE, "tcp", Some(&addr)).await;
        client.connect(&source_addr).await.unwrap();
        (SOURCE, Some(child))
    };
    let manifest = ledger_manifest();
    let state = deploy_and_observe(&client, &manifest, &[node, TARGET, TARGET]).await;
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
    open().reconcile_once(&state, &client).await.unwrap();
    let store = FileStateStore::open(&journal, Default::default()).unwrap();
    let mut saved = store.latest().unwrap().unwrap();
    let old = saved.mirrors.get_mut(node).unwrap();
    let session = old.session;
    client
        .control_mirror(
            node,
            MirrorControl::Allocate {
                owner: old.owner.clone(),
                session,
            },
        )
        .await
        .unwrap();
    old.policies[0].shadow_path = if colocated {
        "/user/ledger".into()
    } else {
        format!("parrot://{TARGET}/user/ledger")
    };
    client
        .control_mirror(
            node,
            MirrorControl::Apply {
                session,
                revision: old.revision,
                policies: old.policies.clone(),
            },
        )
        .await
        .unwrap();
    old.phase = MirrorIntentPhase::Applied;
    old.target_slots = empty_map.then(Default::default);
    let revision = saved.revision;
    saved.revision += 1;
    store.commit(Some(revision), &saved).unwrap();
    drop(store);
    let ledger = dir.join("ledger");
    if used {
        assert_eq!(increment(&client, node, "reader", 41).await, 41);
        wait_file(&dir.join("handling")).await;
        assert_eq!(fs::read_to_string(dir.join("ledger")).unwrap(), "");
    }
    let mut removed = manifest.clone();
    removed.mirrors.clear();
    open().submit(removed).unwrap();
    if used && colocated {
        let mut replacement = None;
        if empty_map {
            fs::write(dir.join("release"), []).unwrap();
            client.stop_component(node, "/user/ledger").await.unwrap();
            assert_eq!(fs::read_to_string(&ledger).unwrap(), "41\n");
            let deployment = manifest
                .component("ledger")
                .unwrap()
                .deployment_with_limits(&manifest.version, &Default::default())
                .unwrap();
            client.deploy_component(node, deployment).await.unwrap();
            fs::remove_file(dir.join("release")).unwrap();
            fs::remove_file(dir.join("handling")).unwrap();
            let caller = client.clone();
            replacement = Some(tokio::spawn(async move {
                increment(&caller, TARGET, "ledger", 41).await
            }));
            wait_file(&dir.join("handling")).await;
        } else {
            // Observe the source fence before dropping the pending controller.
            let observer = RemoteActorSystem::new(
                RemoteConfig::tcp("observer.test", None).with_mtls(issue("observer.test"), []),
                Arc::new(Empty),
            )
            .unwrap();
            observer.start().await.unwrap();
            observer.connect(&addr).await.unwrap();
            let mut controller = open();
            let closing = controller.reconcile_once(&state, &client);
            tokio::pin!(closing);
            let fenced = async {
                loop {
                    if matches!(
                        observer
                            .control_mirror(node, MirrorControl::Status { session })
                            .await
                            .unwrap(),
                        MirrorControlReply::Session {
                            phase: parrot_remote::mirror_control::MirrorSessionPhase::Closing,
                            ..
                        }
                    ) {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            };
            tokio::select! {
                result = &mut closing => panic!("confirmation returned while original mailbox was blocked: {result:?}"),
                observed = tokio::time::timeout(Duration::from_secs(10),fenced) => observed.unwrap()
            }
            assert!(
                tokio::time::timeout(Duration::from_millis(100), &mut closing)
                    .await
                    .is_err()
            );
            assert_eq!(fs::read_to_string(&ledger).unwrap(), "");
            observer.shutdown().await.unwrap();
        }
        assert_eq!(open().responsibilities()[node].session, session);
        if replacement.is_none() {
            assert_eq!(increment(&client, node, "reader", 53).await, 94);
            fs::write(dir.join("release"), []).unwrap();
        }
        for _ in 0..12 {
            if open()
                .reconcile_once(&state, &client)
                .await
                .unwrap()
                .converged
            {
                break;
            }
        }
        assert!(open().responsibilities().is_empty());
        assert_eq!(
            client
                .control_mirror(node, MirrorControl::Status { session })
                .await
                .unwrap(),
            MirrorControlReply::Retired { session }
        );
        if let Some(request) = replacement {
            assert!(!request.is_finished());
            assert_eq!(fs::read_to_string(&ledger).unwrap(), "41\n");
            assert_eq!(increment(&client, node, "reader", 53).await, 94);
            fs::write(dir.join("release"), []).unwrap();
            assert_eq!(request.await.unwrap(), 41);
        }
    } else if used {
        for _ in 0..2 {
            let result = open().reconcile_once(&state, &client).await;
            let reopened = open();
            assert_eq!(
                reopened.responsibilities().get(node).map(|e| e.session),
                Some(session),
                "used path lost its original session: {result:?}"
            );
            assert!(result
                .unwrap_err()
                .contains("published to a path without a target generation"));
        }
        assert_eq!(increment(&client, node, "reader", 53).await, 94);
        fs::write(dir.join("release"), []).unwrap();
    } else {
        // Reopen after every remote step so a completed confirmation must be durable.
        for _ in 0..12 {
            if open()
                .reconcile_once(&state, &client)
                .await
                .unwrap()
                .converged
            {
                break;
            }
        }
        let mut controller = open();
        assert!(controller.responsibilities().is_empty());
        assert_eq!(
            client
                .control_mirror(node, MirrorControl::Status { session })
                .await
                .unwrap(),
            MirrorControlReply::Retired { session }
        );
        controller.submit(manifest.clone()).unwrap();
        reconcile(&mut controller, &state, &client).await;
        assert_eq!(
            controller.responsibilities()[node]
                .target_slots
                .as_ref()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(increment(&client, node, "reader", 53).await, 53);
    }
    let expected = if used && colocated && empty_map {
        "41\n41\n"
    } else if used {
        "41\n"
    } else {
        "53\n"
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        while fs::read_to_string(dir.join("ledger")).unwrap() != expected {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    if let Some(child) = source.as_mut() {
        stop_node(child, "legacy path source").await;
    }
    fs::write(dir.join("finish"), []).unwrap();
    assert!(tokio::time::timeout(Duration::from_secs(30), target.wait())
        .await
        .unwrap()
        .unwrap()
        .success());
    assert_eq!(fs::read_to_string(dir.join("ledger")).unwrap(), expected);
    eprintln!("colocated={colocated} used={used} empty_map={empty_map} ledger={expected:?}");
    client.shutdown().await.unwrap();
}
