// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_app::{
    orchestrator::{MirrorSupervisor, ObservedNode, ObservedState, SystemClock},
    AppManifest, EngineKind,
};
use parrot_remote::mirror_control::{MirrorControl, MirrorControlReply};

pub(super) const SOURCE: &str = "second-node.test";
pub(super) const TARGET: &str = "wasm-node.test";

pub(super) async fn reconcile(
    controller: &mut MirrorSupervisor,
    observed: &ObservedState,
    client: &Arc<RemoteActorSystem>,
) {
    for _ in 0..12 {
        if controller
            .reconcile_once(observed, client)
            .await
            .unwrap()
            .converged
        {
            return;
        }
    }
    panic!("mirror configuration did not converge");
}

pub(super) async fn deploy_and_observe(
    client: &Arc<RemoteActorSystem>,
    manifest: &AppManifest,
    nodes: &[&str],
) -> ObservedState {
    assert_eq!(manifest.components.len(), nodes.len());
    let mut state = ObservedState {
        links_known: true,
        ..Default::default()
    };
    for (spec, &node) in manifest.components.iter().zip(nodes) {
        client
            .deploy_component(
                node,
                spec.deployment_with_limits(&manifest.version, &Default::default())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = client
            .component_status(node, &format!("/user/{}", spec.name))
            .await
            .unwrap();
        if !state.node_metadata.contains_key(node) {
            state.live_nodes.push(node.into());
            state.node_metadata.insert(
                node.into(),
                ObservedNode {
                    engine: EngineKind::Parrot,
                    role: String::new(),
                    realm: String::new(),
                    labels: vec![],
                },
            );
        }
        state.components.insert(spec.name.clone(), status);
        state.component_nodes.insert(spec.name.clone(), node.into());
    }
    state
}

async fn bump(source: &BoxedActorRef, value: u8) {
    source
        .ask(WasmTell {
            type_key: "bump".into(),
            payload: vec![value],
        })
        .await
        .unwrap();
}

async fn total(actor: &BoxedActorRef) -> u64 {
    u64::from_le_bytes(ask(actor, "counter", &[]).await.try_into().unwrap())
}

#[tokio::test]
async fn replacement_requires_a_new_mirror_target_generation() {
    let temp = Temp::new();
    let issue = issue_credentials(&temp);
    let _ = issue(TARGET);
    let _ = issue(SOURCE);
    let operator = issue("operator.test");
    let (mut target_node, target_addr) =
        start_node_with_admins(&temp, TARGET, "tcp", None, "operator.test,second-node.test").await;
    let (mut source_node, source_addr) = start_node(&temp, SOURCE, "tcp", Some(&target_addr)).await;
    let client = RemoteActorSystem::new(
        RemoteConfig::tcp("operator.test", Some("127.0.0.1:0".parse().unwrap()))
            .with_mtls(operator, []),
        Arc::new(Empty),
    )
    .unwrap();
    client.start().await.unwrap();
    for address in [&target_addr, &source_addr] {
        client.connect(address).await.unwrap();
    }
    let AdminArtifactRef::Wasm { digest, uri } = component().artifact else {
        unreachable!()
    };
    let mut manifest = String::from("name='generation-test'\nversion='1.0.0'\n");
    for name in ["reader", "counter"] {
        manifest.push_str(&format!("[[components]]\nname='{name}'\nengine='parrot'\nartifact={{Wasm={{digest='{digest}',uri='{uri}'}}}}\n"));
    }
    manifest.push_str("[[mirrors]]\nsource='reader'\nshadow='counter'\ndelivery_timeout_ms=2500\n");
    let manifest = AppManifest::from_toml(&manifest).unwrap();
    let journal = temp.0.join("journal");
    std::fs::create_dir(&journal).unwrap();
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
    let state = deploy_and_observe(&client, &manifest, &[SOURCE, TARGET]).await;
    reconcile(&mut controller, &state, &client).await;
    let first = controller.responsibilities()[SOURCE].clone();
    let source: BoxedActorRef = Box::new(
        client
            .remote_ref("parrot://second-node.test/user/reader")
            .unwrap(),
    );
    let target: BoxedActorRef = Box::new(
        client
            .remote_ref("parrot://wasm-node.test/user/counter")
            .unwrap(),
    );
    bump(&source, 37).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while total(&target).await != 37 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    drop(controller);
    let expected = manifest.components[1]
        .deployment_with_limits(&manifest.version, &Default::default())
        .unwrap();
    let peer = client.component_peer(TARGET).unwrap();
    let original = peer
        .resolve_instance(expected.clone(), "/user/counter")
        .await
        .unwrap();
    client
        .stop_component(TARGET, "/user/counter")
        .await
        .unwrap();
    peer.deploy(expected.clone()).await.unwrap();
    let replaced = peer
        .resolve_instance(expected, "/user/counter")
        .await
        .unwrap();
    assert_ne!(original.generation, replaced.generation);
    assert_eq!(total(&target).await, 0);
    bump(&source, 47).await;
    // Source accounting is available on a locally registered mirror. Exercise
    // the same persisted selector with a direct mTLS request and wait for its
    // rejection; an ordinary lookup would admit the message to the replacement.
    let policy = &first.policies[0];
    let probe = client
        .register_wire_mirror(
            parrot_remote::mirror::WireMirrorPolicy::new("/probe", &policy.shadow_path),
            Default::default(),
        )
        .unwrap();
    let sender = RemoteActorSystem::new(
        RemoteConfig::tcp("deploy.test", None).with_mtls(issue("deploy.test"), []),
        Arc::new(Empty),
    )
    .unwrap();
    sender.start().await.unwrap();
    sender
        .connect(&NodeAddr::tcp(
            "operator.test",
            client.local_addr().unwrap(),
        ))
        .await
        .unwrap();
    let endpoint = sender.remote_ref("parrot://operator.test/probe").unwrap();
    // Ingress mirrors before primary lookup, including this missing endpoint.
    assert!(endpoint
        .ask(WasmTell {
            type_key: "bump".into(),
            payload: vec![11]
        })
        .await
        .is_err());
    tokio::time::timeout(Duration::from_secs(5), async {
        while probe.stats().failed + probe.stats().delivered + probe.stats().timed_out == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let stats = probe.stats();
    let stale_total = total(&target).await;
    eprintln!("old_total=37 replacement_after_stale={stale_total} stale_probe={stats:?}");
    assert_eq!(
        (stats.failed, stats.timed_out, stats.delivered, stale_total),
        (1, 0, 0, 0)
    );
    probe.close();
    probe.wait_closed().await;
    let mut controller = open();
    assert_eq!(controller.responsibilities()[SOURCE], first);
    reconcile(&mut controller, &state, &client).await;
    let second = &controller.responsibilities()[SOURCE];
    assert_ne!(second.session, first.session);
    assert_eq!(
        client
            .control_mirror(
                SOURCE,
                MirrorControl::Status {
                    session: first.session
                }
            )
            .await
            .unwrap(),
        MirrorControlReply::Retired {
            session: first.session
        }
    );
    bump(&source, 53).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while total(&target).await != 53 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    eprintln!("replacement_after_rebind=53");
    let session = second.session;
    let signal_target = |signal: &str| {
        assert!(std::process::Command::new("kill")
            .args([signal, &target_node.id().unwrap().to_string()])
            .status()
            .unwrap()
            .success());
    };
    let mut removed = manifest.clone();
    removed.mirrors.clear();
    controller.submit(removed).unwrap();
    signal_target("-STOP");
    {
        let close = controller.reconcile_once(&state, &client);
        tokio::pin!(close);
        let source_retired = async {
            loop {
                if client
                    .control_mirror(SOURCE, MirrorControl::Status { session })
                    .await
                    .unwrap()
                    == (MirrorControlReply::Retired { session })
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::pin!(source_retired);
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                _ = &mut close => source_retired.await,
                () = &mut source_retired => {
                    let _ = tokio::time::timeout(Duration::from_millis(200), &mut close).await;
                }
            }
        })
        .await
        .unwrap();
    }
    drop(controller);
    let mut recovered = open();
    eprintln!(
        "target_suspended=true recovered_responsibilities={}",
        recovered.responsibilities().len()
    );
    assert!(
        recovered.responsibilities().contains_key(SOURCE),
        "source receipt erased the pending target obligation"
    );
    assert_eq!(
        format!("{:?}", recovered.responsibilities()[SOURCE].phase),
        "RetiringTargets"
    );
    assert_eq!(recovered.responsibilities()[SOURCE].session, session);
    stop_node(&mut source_node, "retired source").await;
    signal_target("-CONT");
    reconcile(&mut recovered, &state, &client).await;
    assert!(recovered.responsibilities().is_empty());
    bump(&target, 7).await;
    assert_eq!(
        total(&target).await,
        60,
        "retiring the mirror must keep the target serving"
    );
    eprintln!("target_resumed=true remaining_responsibilities=0 target_total=60");
    sender.shutdown().await.unwrap();
    client.shutdown().await.unwrap();
    stop_node(&mut target_node, "target").await;
}
