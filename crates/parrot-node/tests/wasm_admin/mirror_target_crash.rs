// SPDX-License-Identifier: AGPL-3.0-only
use super::{
    mirror_generation::{deploy_and_observe, reconcile, TARGET},
    mirror_ledger::{increment, ledger_manifest, start_ledger_node, wait_file},
    *,
};
use parrot_app::orchestrator::{mirror::MirrorIntentPhase, MirrorSupervisor, SystemClock};
use parrot_remote::mirror_control::{MirrorControl, MirrorControlReply, MirrorTarget};
use std::fs;

// The failed target sorts before the healthy local shadow in the journal.
const SOURCE: &str = "z-source.test";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn target_crash_before_business_commit() {
    crash_target(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn target_crash_after_business_commit_before_return() {
    crash_target(true).await;
}

async fn crash_target(committed: bool) {
    let temp = Temp::new();
    let dir = &temp.0;
    let issue = issue_credentials(&temp);
    issue(TARGET);
    issue(SOURCE);
    let management = |name| {
        RemoteActorSystem::new(
            RemoteConfig::tcp(name, None).with_mtls(issue(name), []),
            Arc::new(Empty),
        )
        .unwrap()
    };
    let client = management("operator.test");
    let recovery = management("observer.test");
    let (mut target, target_addr) = start_ledger_node(dir).await;
    let (mut source, source_addr) = start_node_with_admins(
        &temp,
        SOURCE,
        "tcp",
        Some(&target_addr),
        "operator.test,observer.test",
    )
    .await;
    client.start().await.unwrap();
    client.connect(&source_addr).await.unwrap();
    client.connect(&target_addr).await.unwrap();

    let mut manifest = ledger_manifest();
    let neighbor = manifest
        .components
        .iter_mut()
        .find(|c| c.name == "neighbor")
        .unwrap();
    neighbor.name = "counter".into();
    let mut local = neighbor.clone();
    local.name = "drain-target".into();
    manifest.components.push(local);
    let mut second = manifest.mirrors[0].clone();
    second.source = "counter".into();
    second.shadow = "drain-target".into();
    manifest.mirrors.push(second);
    // TARGET also owns a source session and sorts first in the control journal.
    for name in ["other-reader", "other-shadow"] {
        let mut component = manifest.component("counter").unwrap().clone();
        component.name = name.into();
        manifest.components.push(component);
    }
    let mut third = manifest.mirrors[0].clone();
    third.source = "other-reader".into();
    third.shadow = "other-shadow".into();
    manifest.mirrors.push(third);
    let mut state = deploy_and_observe(
        &client,
        &manifest,
        &[SOURCE, TARGET, SOURCE, SOURCE, TARGET, TARGET],
    )
    .await;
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
    let old = controller.responsibilities()[SOURCE].clone();
    let lost_source = controller.responsibilities()[TARGET].session;
    assert_eq!(increment(&client, SOURCE, "counter", 3).await, 3);
    tokio::time::timeout(Duration::from_secs(10), async {
        while increment(&client, SOURCE, "drain-target", 0).await != 3 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let slots = old.target_slots.as_ref().unwrap();
    assert_eq!(slots.len(), 2);
    let mut bindings = slots.iter().map(|(path, slot)| {
        (
            *slot,
            MirrorTarget {
                source: SOURCE.into(),
                source_session: old.session,
                address: parrot_remote::mirror::parse_instance_shadow(path).unwrap(),
            },
        )
    });
    let (lost, old_target) = bindings.next().unwrap();
    let (healthy, local_target) = bindings.next().unwrap();
    assert_eq!(old_target.address.node, TARGET);
    assert_eq!(local_target.address.node, SOURCE);
    assert!(matches!(
        client
            .control_mirror(
                SOURCE,
                MirrorControl::InspectTarget {
                    session: healthy,
                    target: local_target.clone(),
                }
            )
            .await
            .unwrap(),
        MirrorControlReply::BoundTarget { .. }
    ));

    if committed {
        fs::write(dir.join("hold-after-sync"), []).unwrap();
        fs::write(dir.join("release"), []).unwrap();
    }
    assert_eq!(increment(&client, SOURCE, "reader", 37).await, 37);
    assert_eq!(increment(&client, SOURCE, "reader", 41).await, 78);
    wait_file(&dir.join(if committed { "synced" } else { "handling" })).await;
    let expected = if committed { "37\n41\n" } else { "37\n" };
    let ledger = dir.join("ledger");
    assert_eq!(fs::read_to_string(&ledger).unwrap(), expected);
    let mut removed = manifest.clone();
    removed.mirrors.clear();
    controller.submit(removed).unwrap();
    drop(controller);
    target.kill().await.unwrap();
    assert!(!target.wait().await.unwrap().success());
    fs::remove_file(dir.join("ready")).unwrap();
    let (mut replacement, replacement_addr) = start_ledger_node(dir).await;
    recovery.start().await.unwrap();
    recovery.connect(&replacement_addr).await.unwrap();
    recovery.connect(&source_addr).await.unwrap();
    let candidate = recovery
        .control_mirror(TARGET, MirrorControl::TargetCandidate)
        .await
        .unwrap()
        .session();
    assert_ne!(candidate.incarnation, lost.incarnation);
    let deployment = manifest
        .component("ledger")
        .unwrap()
        .deployment_with_limits(&manifest.version, &Default::default())
        .unwrap();
    recovery
        .deploy_component(TARGET, deployment.clone())
        .await
        .unwrap();
    let instance = recovery
        .component_peer(TARGET)
        .unwrap()
        .resolve_instance(deployment, "/user/ledger")
        .await
        .unwrap();
    assert_ne!(instance.generation, old_target.address.generation);
    state.components.insert(
        "ledger".into(),
        recovery
            .component_status(TARGET, "/user/ledger")
            .await
            .unwrap(),
    );
    assert_eq!(fs::read_to_string(&ledger).unwrap(), expected);
    for _ in 0..2 {
        let mut reopened = open();
        let error = reopened
            .reconcile_once(&state, &recovery)
            .await
            .unwrap_err();
        drop(reopened);
        let reopened = open();
        let entry = &reopened.responsibilities()[SOURCE];
        assert_eq!(entry.phase, MirrorIntentPhase::RetiringTargets);
        let failed_source = &reopened.responsibilities()[TARGET];
        assert_eq!(failed_source.session, lost_source);
        assert_eq!(failed_source.phase, MirrorIntentPhase::Closing);
        assert!(
            error.contains("unknown mirror session incarnation"),
            "{error}"
        );
        assert_eq!(
            recovery
                .control_mirror(
                    SOURCE,
                    MirrorControl::Status {
                        session: old.session
                    }
                )
                .await
                .unwrap(),
            MirrorControlReply::Retired {
                session: old.session
            }
        );
        let pending = entry.target_slots.as_ref().unwrap();
        eprintln!(
            "committed={committed} ledger={expected:?} pending_slots={} error={error}",
            pending.len()
        );
        assert_eq!(
            pending.values().copied().collect::<Vec<_>>(),
            vec![lost],
            "the healthy target must retire independently of the crashed target"
        );
        assert_eq!(
            recovery
                .control_mirror(
                    SOURCE,
                    MirrorControl::InspectTarget {
                        session: healthy,
                        target: local_target.clone(),
                    }
                )
                .await
                .unwrap(),
            MirrorControlReply::Retired { session: healthy }
        );
    }
    assert_eq!(increment(&client, SOURCE, "counter", 11).await, 14);
    assert_eq!(increment(&client, SOURCE, "drain-target", 0).await, 3);
    assert_eq!(increment(&recovery, TARGET, "ledger", 53).await, 53);
    fs::write(dir.join("finish"), []).unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(30), replacement.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    assert_eq!(
        fs::read_to_string(ledger).unwrap(),
        format!("{expected}53\n")
    );
    stop_node(&mut source, "surviving mirror source").await;
    recovery.shutdown().await.unwrap();
    client.shutdown().await.unwrap();
}
