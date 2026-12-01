// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_app::orchestrator::{AppSupervisor, MemStateStore, SystemClock};
use parrot_remote::component_instance::{ComponentInstance, ComponentWiring};
use std::collections::BTreeMap;

const DEADLINE: Duration = Duration::from_secs(3);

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
    state
}
