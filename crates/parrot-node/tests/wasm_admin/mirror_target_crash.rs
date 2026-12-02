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
    let mut local = manifest.component("neighbor").unwrap().clone();
    local.name = "local-shadow".into();
    manifest.components.push(local);
    let mut second = manifest.mirrors[0].clone();
    second.source = "neighbor".into();
    second.shadow = "local-shadow".into();
    manifest.mirrors.push(second);
    let mut state = deploy_and_observe(&client, &manifest, &[SOURCE, TARGET, SOURCE, SOURCE]).await;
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
        assert!(error.contains("unknown target incarnation"), "{error}");
        drop(reopened);
        let reopened = open();
        let entry = &reopened.responsibilities()[SOURCE];
        assert_eq!(entry.phase, MirrorIntentPhase::RetiringTargets);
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
