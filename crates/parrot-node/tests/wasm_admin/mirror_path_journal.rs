// SPDX-License-Identifier: AGPL-3.0-only
use super::{
    mirror_generation::{deploy_and_observe, reconcile, SOURCE, TARGET},
    mirror_ledger::{
        increment, ledger_manifest, start_ledger_binary, start_ledger_node, wait_file,
    },
    *,
};
use parrot_app::orchestrator::{
    mirror::MirrorIntentPhase, DesiredStateStore, FileStateStore, MirrorSupervisor, SystemClock,
};
use parrot_remote::mirror_control::{MirrorControl, MirrorControlReply};
use std::fs;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PathCase {
    Unused,
    Published,
    Replaced,
    AdmissionOnly,
    OldSource,
    CrashBeforeSync,
    CrashAfterSync,
}

#[tokio::test]
async fn unused_remote_path_migrates_and_delivers_to_an_instance() {
    recover(false, PathCase::Unused).await;
}
#[tokio::test]
async fn used_remote_path_waits_for_its_original_mailbox() {
    recover(false, PathCase::Published).await;
}
#[tokio::test]
async fn replaced_remote_path_never_waits_on_the_new_mailbox() {
    recover(false, PathCase::Replaced).await;
}
#[tokio::test]
async fn used_colocated_path_waits_for_its_original_mailbox() {
    recover(true, PathCase::Published).await;
}
#[tokio::test]
async fn replaced_colocated_path_never_waits_on_the_new_mailbox() {
    recover(true, PathCase::Replaced).await;
}

#[tokio::test]
#[ignore = "requires a pre-drain wasm_admin executable in PARROT_TEST_PRE_DRAIN_LEDGER"]
async fn old_target_admits_without_proving_retirement() {
    recover(false, PathCase::AdmissionOnly).await;
}
#[tokio::test]
#[ignore = "requires a pre-drain parrot-node executable in PARROT_TEST_PRE_DRAIN_SOURCE"]
async fn old_source_preserves_legacy_path_responsibility() {
    recover(false, PathCase::OldSource).await;
}
#[tokio::test]
async fn target_exit_before_sync_keeps_the_original_responsibility() {
    recover(false, PathCase::CrashBeforeSync).await;
}
#[tokio::test]
async fn target_exit_after_sync_keeps_the_original_responsibility() {
    recover(false, PathCase::CrashAfterSync).await;
}

#[tokio::test]
async fn development_nodes_keep_original_session_until_shadow_write() {
    development_recovery(SourceCrash::None).await;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SourceCrash {
    None,
    BeforeProof,
    AfterConfirmation,
    AfterRetirement,
    EmptyDirectory,
}

#[tokio::test]
async fn source_crash_before_proof_preserves_responsibility() {
    development_recovery(SourceCrash::BeforeProof).await;
}

#[tokio::test]
async fn source_crash_after_retirement_recovers_lost_controller_replies() {
    development_recovery(SourceCrash::AfterRetirement).await;
}

#[tokio::test]
async fn source_crash_after_confirmation_before_close_recovers_joined_workers() {
    development_recovery(SourceCrash::AfterConfirmation).await;
}

#[tokio::test]
async fn source_crash_same_name_empty_directory_cannot_prove_retirement() {
    development_recovery(SourceCrash::EmptyDirectory).await;
}

#[tokio::test]
async fn source_crash_mtls_retirement_still_waits_for_bound_target() {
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
    fs::create_dir(dir.join(format!("{SOURCE}.mirror-receipts"))).unwrap();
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
    let original = controller.responsibilities()[SOURCE].clone();
    assert_eq!(original.target_slots.as_ref().unwrap().len(), 1);
    assert_eq!(increment(&client, SOURCE, "reader", 41).await, 41);
    wait_file(&dir.join("handling")).await;
    let mut removed = manifest.clone();
    removed.mirrors.clear();
    controller.submit(removed).unwrap();
    drop(controller);
    let session = original.session;
    assert_eq!(
        client
            .control_mirror(SOURCE, MirrorControl::Close { session })
            .await
            .unwrap(),
        MirrorControlReply::Retired { session }
    );
    source.kill().await.unwrap();
    assert!(!source.wait().await.unwrap().success());
    let (mut replacement, addr) = start_node(&temp, SOURCE, "tcp", Some(&target_addr)).await;
    client.connect(&addr).await.unwrap();
    assert_eq!(
        client
            .control_mirror(SOURCE, MirrorControl::Status { session })
            .await
            .unwrap(),
        MirrorControlReply::Retired { session }
    );
    let mut controller = open();
    let waiting = controller.reconcile_once(&state, &client);
    assert!(tokio::time::timeout(Duration::from_millis(500), waiting)
        .await
        .is_err());
    drop(controller);
    let mut controller = open();
    let pending = &controller.responsibilities()[SOURCE];
    assert_eq!(pending.phase, MirrorIntentPhase::RetiringTargets);
    assert_eq!(pending.session, session);
    assert_eq!(pending.target_slots, original.target_slots);
    assert_eq!(fs::read_to_string(dir.join("ledger")).unwrap(), "");
    fs::write(dir.join("release"), []).unwrap();
    reconcile(&mut controller, &state, &client).await;
    assert!(controller.responsibilities().is_empty());
    fs::write(dir.join("finish"), []).unwrap();
    assert!(tokio::time::timeout(Duration::from_secs(20), target.wait())
        .await
        .unwrap()
        .unwrap()
        .success());
    assert_eq!(fs::read_to_string(dir.join("ledger")).unwrap(), "41\n");
    client.shutdown().await.unwrap();
    replacement.kill().await.unwrap();
    replacement.wait().await.unwrap();
}

async fn development_recovery(crash: SourceCrash) {
    let temp = Temp::new();
    let start = async |node: &str, seed: Option<&NodeAddr>| {
        let dir = temp.0.join(node);
        fs::create_dir(&dir).unwrap();
        if node == SOURCE && crash != SourceCrash::None {
            fs::create_dir(dir.join("receipts")).unwrap();
        }
        let seeds = seed
            .map(|a| format!("seeds = ['tcp://{}@{}']", a.node_id, a.addr))
            .unwrap_or_default();
        fs::write(dir.join("target.toml"), format!(
            "[remote.node]\nnode_id='{node}'\nscheme='tcp'\nbind='127.0.0.1:0'\n{seeds}\n[remote.security]\nmode='insecure-development'\n"
        )).unwrap();
        super::mirror_ledger::start_configured_ledger(&dir, &std::env::current_exe().unwrap(), node)
            .await
    };
    let (mut target, target_addr) = start(TARGET, None).await;
    let (mut source, source_addr) = start(SOURCE, Some(&target_addr)).await;
    let operator = async |name: &str| {
        let remote = RemoteActorSystem::new(
            RemoteConfig::tcp(name, None).with_insecure_development(),
            Arc::new(Empty),
        )
        .unwrap();
        remote.start().await.unwrap();
        remote.connect(&source_addr).await.unwrap();
        remote
    };
    let client = operator("operator.test").await;
    let observer = operator("observer.test").await;
    client.connect(&target_addr).await.unwrap();
    let manifest = ledger_manifest();
    let state = deploy_and_observe(&client, &manifest, &[SOURCE, TARGET, TARGET]).await;
    let journal = temp.0.join("journal");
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
    let session = intent.session;
    assert_eq!(increment(&client, SOURCE, "reader", 41).await, 41);
    let dir = temp.0.join(TARGET);
    wait_file(&dir.join("handling")).await;
    let mut removed = manifest.clone();
    removed.mirrors.clear();
    controller.submit(removed).unwrap();
    {
        let closing = controller.reconcile_once(&state, &client);
        tokio::pin!(closing);
        let fence = async {
            loop {
                if matches!(
                    observer
                        .control_mirror(SOURCE, MirrorControl::Status { session })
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
            result = &mut closing => panic!("original mailbox still blocked at close: {result:?}"),
            result = tokio::time::timeout(Duration::from_secs(5), fence) => result.unwrap(),
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut closing)
                .await
                .is_err()
        );
    }
    drop(controller);
    let mut controller = open();
    assert_eq!(controller.responsibilities()[SOURCE].session, session);
    assert_eq!(fs::read_to_string(dir.join("ledger")).unwrap(), "");
    let confirm = || MirrorControl::ConfirmLegacyAdmissions {
        session,
        owner: intent.owner.clone(),
        policies: intent.policies.clone(),
    };
    if crash == SourceCrash::BeforeProof {
        source.kill().await.unwrap();
        assert!(!source.wait().await.unwrap().success());
    }
    fs::write(dir.join("release"), []).unwrap();
    if crash != SourceCrash::None {
        if crash != SourceCrash::BeforeProof {
            // The independent observer receives replies while the controller
            // still has only its pre-confirmation journal.
            assert_eq!(
                observer.control_mirror(SOURCE, confirm()).await.unwrap(),
                MirrorControlReply::LegacyAdmissions {
                    session,
                    applied: true
                }
            );
            if crash != SourceCrash::AfterConfirmation {
                assert_eq!(
                    observer
                        .control_mirror(SOURCE, MirrorControl::Close { session })
                        .await
                        .unwrap(),
                    MirrorControlReply::Retired { session }
                );
            }
            source.kill().await.unwrap();
            assert!(!source.wait().await.unwrap().success());
        }
        let srcdir = temp.0.join(SOURCE);
        if crash == SourceCrash::EmptyDirectory {
            fs::rename(srcdir.join("receipts"), srcdir.join("old-receipts")).unwrap();
            fs::create_dir(srcdir.join("receipts")).unwrap();
        }
        fs::remove_file(srcdir.join("ready")).unwrap();
        let (restarted, address) = super::mirror_ledger::start_configured_ledger(
            &srcdir,
            &std::env::current_exe().unwrap(),
            SOURCE,
        )
        .await;
        source = restarted;
        client.connect(&address).await.unwrap();
        observer.connect(&address).await.unwrap();
        let replacement = manifest
            .component("reader")
            .unwrap()
            .deployment_with_limits(&manifest.version, &Default::default())
            .unwrap();
        client.deploy_component(SOURCE, replacement).await.unwrap();
        assert_eq!(increment(&client, SOURCE, "reader", 53).await, 53);
        assert!(observer
            .control_mirror(
                SOURCE,
                MirrorControl::ConfirmLegacyAdmissions {
                    session,
                    owner: "another-owner".into(),
                    policies: intent.policies.clone()
                }
            )
            .await
            .is_err());
        let mut changed = intent.policies.clone();
        changed[0].capacity += 1;
        assert!(observer
            .control_mirror(
                SOURCE,
                MirrorControl::ConfirmLegacyAdmissions {
                    session,
                    owner: intent.owner.clone(),
                    policies: changed
                }
            )
            .await
            .is_err());
    }
    if matches!(
        crash,
        SourceCrash::BeforeProof | SourceCrash::EmptyDirectory
    ) {
        for _ in 0..2 {
            let error = controller
                .reconcile_once(&state, &client)
                .await
                .unwrap_err();
            assert!(
                error.contains("unknown mirror session incarnation"),
                "{error}"
            );
            drop(controller);
            controller = open();
            assert_eq!(controller.responsibilities()[SOURCE].session, session);
        }
    } else {
        reconcile(&mut controller, &state, &client).await;
        assert!(controller.responsibilities().is_empty());
        assert_eq!(
            observer
                .control_mirror(SOURCE, MirrorControl::Status { session })
                .await
                .unwrap(),
            MirrorControlReply::Retired { session }
        );
    }
    observer.shutdown().await.unwrap();
    client.shutdown().await.unwrap();
    for (node, child) in [(SOURCE, &mut source), (TARGET, &mut target)] {
        fs::write(temp.0.join(node).join("finish"), []).unwrap();
        assert!(tokio::time::timeout(Duration::from_secs(20), child.wait())
            .await
            .unwrap()
            .unwrap()
            .success());
    }
    assert_eq!(fs::read_to_string(dir.join("ledger")).unwrap(), "41\n");
}

async fn recover(colocated: bool, case: PathCase) {
    let used = case != PathCase::Unused;
    let empty_map = case == PathCase::Replaced;
    let crash = matches!(case, PathCase::CrashBeforeSync | PathCase::CrashAfterSync);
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
    let (mut target, addr) = if case == PathCase::AdmissionOnly {
        let binary =
            std::env::var_os("PARROT_TEST_PRE_DRAIN_LEDGER").expect("old test executable required");
        start_ledger_binary(dir, std::path::Path::new(&binary)).await
    } else {
        start_ledger_node(dir).await
    };
    client.start().await.unwrap();
    client.connect(&addr).await.unwrap();
    let (node, mut source, control_addr) = if colocated {
        (TARGET, None, addr.clone())
    } else {
        let (child, source_addr) = if case == PathCase::OldSource {
            let binary = std::env::var_os("PARROT_TEST_PRE_DRAIN_SOURCE")
                .expect("old node executable required");
            start_node_binary(
                &temp,
                SOURCE,
                "tcp",
                Some(&addr),
                "operator.test,deploy.test",
                std::path::Path::new(&binary),
            )
            .await
        } else {
            start_node(&temp, SOURCE, "tcp", Some(&addr)).await
        };
        client.connect(&source_addr).await.unwrap();
        (SOURCE, Some(child), source_addr)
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
    if case == PathCase::CrashAfterSync {
        fs::write(dir.join("hold-after-sync"), []).unwrap();
        fs::write(dir.join("release"), []).unwrap();
    }
    if used {
        assert_eq!(increment(&client, node, "reader", 41).await, 41);
        let after_sync = case == PathCase::CrashAfterSync;
        wait_file(&dir.join(if after_sync { "synced" } else { "handling" })).await;
        assert_eq!(
            fs::read_to_string(&ledger).unwrap(),
            if after_sync { "41\n" } else { "" }
        );
    }
    let mut removed = manifest.clone();
    removed.mirrors.clear();
    open().submit(removed).unwrap();
    if crash || matches!(case, PathCase::AdmissionOnly | PathCase::OldSource) {
        if crash {
            target.kill().await.unwrap();
            assert!(!target.wait().await.unwrap().success());
        } else {
            fs::write(dir.join("release"), []).unwrap();
        }
        for _ in 0..2 {
            let error = open().reconcile_once(&state, &client).await.unwrap_err();
            let expected = match case {
                PathCase::OldSource => "published to a path without a target generation",
                PathCase::AdmissionOnly => "lacks an exact remote path mailbox receipt",
                _ => "lacks a target admission receipt",
            };
            assert!(error.contains(expected), "{error}");
            assert_eq!(open().responsibilities()[node].session, session);
            eprintln!("{case:?} retained original session: {error}");
        }
        assert_eq!(increment(&client, node, "reader", 53).await, 94);
    } else if used {
        let mut replacement = None;
        if empty_map {
            fs::write(dir.join("release"), []).unwrap();
            client.stop_component(TARGET, "/user/ledger").await.unwrap();
            assert_eq!(fs::read_to_string(&ledger).unwrap(), "41\n");
            let deployment = manifest
                .component("ledger")
                .unwrap()
                .deployment_with_limits(&manifest.version, &Default::default())
                .unwrap();
            client.deploy_component(TARGET, deployment).await.unwrap();
            fs::remove_file(dir.join("release")).unwrap();
            fs::remove_file(dir.join("handling")).unwrap();
            let caller = client.clone();
            replacement = Some(tokio::spawn(async move {
                increment(&caller, TARGET, "ledger", 41).await
            }));
            wait_file(&dir.join("handling")).await;
        } else {
            // Observe the source fence before dropping the pending controller.
            let identity = if colocated {
                "observer.test"
            } else {
                "deploy.test"
            };
            let observer = RemoteActorSystem::new(
                RemoteConfig::tcp(identity, None).with_mtls(issue(identity), []),
                Arc::new(Empty),
            )
            .unwrap();
            observer.start().await.unwrap();
            observer.connect(&control_addr).await.unwrap();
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
    let expected = if case == PathCase::CrashBeforeSync {
        ""
    } else if used && empty_map {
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
    if !crash {
        fs::write(dir.join("finish"), []).unwrap();
        assert!(tokio::time::timeout(Duration::from_secs(30), target.wait())
            .await
            .unwrap()
            .unwrap()
            .success());
    }
    assert_eq!(fs::read_to_string(dir.join("ledger")).unwrap(), expected);
    eprintln!("colocated={colocated} case={case:?} ledger={expected:?}");
    client.shutdown().await.unwrap();
}
