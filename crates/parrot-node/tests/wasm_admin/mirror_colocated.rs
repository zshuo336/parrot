// SPDX-License-Identifier: AGPL-3.0-only
use super::{
    mirror_generation::{deploy_and_observe, reconcile, TARGET},
    mirror_ledger::{increment, ledger_manifest, start_ledger_node, wait_file},
    *,
};
use parrot_app::orchestrator::{MirrorSupervisor, SystemClock};
use parrot_remote::mirror_control::{MirrorControl, MirrorControlReply};
use std::fs;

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
