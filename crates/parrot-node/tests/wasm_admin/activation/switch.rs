// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_app::orchestrator::{AppSupervisor, MemStateStore, SystemClock};
use parrot_remote::component_instance::{ComponentInstance, ComponentWiring};
use std::collections::BTreeMap;

const DEADLINE: Duration = Duration::from_secs(3);

#[path = "cross_host.rs"]
mod cross_host;

pub(super) async fn call(
    target: &ComponentInstance,
    key: &str,
    payload: &[u8],
) -> Result<Vec<u8>, parrot_api::errors::ActorError> {
    let reply = target
        .ask(
            Box::new(WasmAsk {
                type_key: key.into(),
                payload: payload.into(),
            }),
            DEADLINE,
        )
        .await?;
    Ok(reply.downcast::<parrot_node::WasmReply>().unwrap().0)
}

pub(super) async fn exercise(
    args: &[OsString],
    manifest: &AppManifest,
    controller: &Arc<RemoteActorSystem>,
    business: &Arc<RemoteActorSystem>,
) -> ComponentInstance {
    let plan = AppSupervisor::new(
        manifest.clone(),
        Arc::new(MemStateStore::default()),
        Arc::new(SystemClock),
    )
    .unwrap();
    let reader = controller.component_peer("second-node.test").unwrap();
    let primary = controller.component_peer("wasm-node.test").unwrap();
    let source = reader
        .resolve_wiring_source(plan.deploy_payload(&manifest.components[1]).unwrap())
        .await
        .unwrap();
    let counter = primary
        .resolve_wire_target(
            plan.deploy_payload(&manifest.components[0]).unwrap(),
            "/user/counter",
            &source.node,
        )
        .await
        .unwrap();
    let mut wiring = ComponentWiring {
        source,
        aliases: BTreeMap::from([
            ("/user/count".into(), counter.clone()),
            ("/user/second".into(), counter.clone()),
        ]),
    };
    let original = reader.reconcile_wiring(wiring.clone()).await.unwrap();
    let source_spec = plan.deploy_payload(&manifest.components[1]).unwrap();
    let logic = reader
        .resolve_instance(source_spec.clone(), &original["/user/second"].path)
        .await
        .unwrap();
    let state = reader
        .resolve_instance(source_spec, &original["/user/count"].path)
        .await
        .unwrap();
    if let Some(cli) = manifest_wiring::deploy_receipt(args, "entrypoints ")
        .await
        .unwrap()
    {
        assert_eq!(cli["reader:/user/second"], logic);
        assert_eq!(cli["reader:/user/count"], state);
    }
    let logic = logic.connect(business).unwrap();
    let state = state.connect(business).unwrap();
    let pinned = original["/user/second"].connect(business).unwrap();
    let prior = u64::from_le_bytes(
        call(&state, "counter", &[])
            .await
            .unwrap()
            .try_into()
            .unwrap(),
    );
    let input = 7u64.to_le_bytes();
    assert_eq!(
        call(&logic, "up", &input).await.unwrap(),
        8u64.to_le_bytes()
    );

    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../parrot-wasm/tests/fixtures/trace-component.wasm");
    let mut next = plan.deploy_payload(&manifest.components[0]).unwrap();
    next.name = "next-service".into();
    next.version = "3.0.0".into();
    next.artifact = AdminArtifactRef::Wasm {
        digest: "sha256:9f4e0c5c36b79319780ca715ea59848736b262e0934b2be21fa70b4f99507c21".into(),
        uri: url::Url::from_file_path(path).unwrap().into(),
    };
    let candidate = reader.stage(next.clone()).await.unwrap();
    let target = reader
        .resolve_wire_target(next, "/user/next-service", &wiring.source.node)
        .await
        .unwrap();
    wiring.aliases.insert("/user/second".into(), target);
    let switched = reader.reconcile_wiring(wiring.clone()).await.unwrap();
    assert_eq!(original["/user/count"], switched["/user/count"]);
    assert_ne!(original["/user/second"], switched["/user/second"]);
    assert!(matches!(
        call(&pinned, "up", &input).await,
        Err(parrot_api::errors::ActorError::ActorNotFound(_))
    ));
    assert_eq!(call(&logic, "echo", b"on-v3").await.unwrap(), b"on-v3");
    assert_eq!(
        call(&logic, "calls", &[]).await.unwrap(),
        1u64.to_le_bytes()
    );
    state
        .tell(
            Box::new(WasmTell {
                type_key: "bump".into(),
                payload: vec![17],
            }),
            DEADLINE,
        )
        .await
        .unwrap();
    // Re-activate the original published manifest with the same CLI/journal.
    deploy(args).await.unwrap();
    assert_eq!(
        call(&logic, "up", &input).await.unwrap(),
        8u64.to_le_bytes()
    );
    assert_eq!(
        call(&state, "counter", &[]).await.unwrap(),
        (prior + 17).to_le_bytes()
    );
    candidate.retire(DEADLINE).await.unwrap();
    release_routes(args, manifest, &logic, &state, prior + 17, business).await;
    state
}

async fn release_routes(
    active: &[OsString],
    manifest: &AppManifest,
    logic: &ComponentInstance,
    state: &ComponentInstance,
    total: u64,
    business: &Arc<RemoteActorSystem>,
) {
    let dir = Path::new(&active[6]).parent().unwrap();
    let mut next = manifest.clone();
    next.version = "3.0.0".into();
    next.wiring.clear();
    next.components.truncate(1);
    next.components[0].name = "next-service".into();
    next.components[0].artifact = parrot_app::ArtifactRef::Props {
        factory: "deploy.counter".into(),
    };
    std::fs::write(dir.join("native.toml"), next.to_toml().unwrap()).unwrap();
    let mut config: toml::Table = std::fs::read_to_string(&active[2])
        .unwrap()
        .parse()
        .unwrap();
    config["remote"]["node"]["seeds"]
        .as_array_mut()
        .unwrap()
        .retain(|s| s.as_str().unwrap().contains("://wasm-node.test@"));
    std::fs::write(
        dir.join("native-controller.toml"),
        toml::to_string(&config).unwrap(),
    )
    .unwrap();
    std::fs::write(
        dir.join("native-inventory.toml"),
        "[\"wasm-node.test\"]\nengine='parrot'\nrole='primary'\nrealm=''\nlabels=[]\n",
    )
    .unwrap();
    std::fs::create_dir(dir.join("native-journal")).unwrap();
    let mut stage = active.to_vec();
    stage[0] = "stage".into();
    for (i, file) in [
        (2, "native-controller.toml"),
        (4, "native-inventory.toml"),
        (6, "native.toml"),
        (8, "native-journal"),
    ] {
        stage[i] = dir.join(file).into_os_string();
    }
    deploy(&stage).await.unwrap();
    let route = dir.join("routes.toml");
    std::fs::write(&route, "manifest='native.toml'\ninventory='native-inventory.toml'\njournal='native-journal'\n[aliases]\n'reader:/user/second'='next-service:/user/next-service'\n").unwrap();
    let mut switch = active.to_vec();
    switch.extend(["--release-routes".into(), route.into_os_string()]);
    if let Some(binary) = std::env::var_os("PARROT_TEST_APP_BINARY") {
        let bindings = deploy(active).await.unwrap().unwrap();
        let old = bindings["reader:/user/second"].connect(business).unwrap();
        let (_reader, output) = super::interruption::full_output();
        let mut child = tokio::process::Command::new(binary)
            .args(&switch)
            .stdout(output)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                assert!(
                    child.try_wait().unwrap().is_none(),
                    "CLI exited before publishing native release"
                );
                if matches!(
                    call(&old, "up", &7u64.to_le_bytes()).await,
                    Err(parrot_api::errors::ActorError::ActorNotFound(_))
                ) {
                    if let Ok(reply) = logic.ask(Box::new(parrot_node::NGetTotal), DEADLINE).await {
                        assert_eq!(reply.downcast::<parrot_node::NTotal>().unwrap().0, 0);
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("native release did not publish");
        child.kill().await.unwrap();
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(child.wait().await.unwrap().signal(), Some(libc::SIGKILL));
        let record = Path::new(&active[8]).join("stage.json");
        let pending = std::fs::read(&record).unwrap();
        assert!(
            serde_json::from_slice::<serde_json::Value>(&pending).unwrap()["activation"]
                .is_object()
        );
        let wrong = deploy(active).await.unwrap_err();
        assert!(
            wrong.contains("differs from the pending activation decision"),
            "{wrong}"
        );
        assert_eq!(std::fs::read(&record).unwrap(), pending);
        println!("interrupted published native route; conflicting rollback refused; pending decision preserved");
    }
    deploy(&switch)
        .await
        .expect("activate staged native release through CLI");
    let native = logic
        .ask(Box::new(parrot_node::NInc(41)), DEADLINE)
        .await
        .unwrap()
        .downcast::<parrot_node::NTotal>()
        .unwrap();
    assert_eq!(native.0, 41);
    assert_eq!(
        call(state, "counter", &[]).await.unwrap(),
        total.to_le_bytes()
    );
    deploy(active).await.unwrap();
    assert_eq!(
        call(logic, "up", &7u64.to_le_bytes()).await.unwrap(),
        8u64.to_le_bytes()
    );
    deploy(&switch).await.unwrap();
    assert_eq!(
        logic
            .ask(Box::new(parrot_node::NGetTotal), DEADLINE)
            .await
            .unwrap()
            .downcast::<parrot_node::NTotal>()
            .unwrap()
            .0,
        41
    );
    deploy(active).await.unwrap();
    stage[0] = "retire".into();
    deploy(&stage).await.unwrap();
    let mut replace = stage.clone();
    replace[0] = "stage".into();
    std::fs::create_dir(dir.join("native-replacement")).unwrap();
    replace[8] = dir.join("native-replacement").into_os_string();
    deploy(&replace).await.unwrap();
    let refused = deploy(&switch).await.unwrap_err();
    assert!(refused.contains("next-service"), "{refused}");
    assert_eq!(
        call(logic, "up", &7u64.to_le_bytes()).await.unwrap(),
        8u64.to_le_bytes()
    );
    replace[0] = "retire".into();
    deploy(&replace).await.unwrap();
    println!("release routing: Wasm up=8; native increment=41; unaffected counter={total}; rollback up=8; native resume=41; replaced candidate refused");
}
