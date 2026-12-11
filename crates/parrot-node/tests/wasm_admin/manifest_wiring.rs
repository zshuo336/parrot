// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_app::{
    orchestrator::{AppSupervisor, MemStateStore, ObservedNode, SystemClock},
    AppManifest, WireSpec,
};
use parrot_remote::component_instance::ComponentAddress;
use std::{collections::BTreeMap, ffi::OsString, path::Path};

type Addresses = BTreeMap<String, ComponentAddress>;

pub(super) async fn deploy(args: &[OsString]) -> Result<Option<Addresses>, String> {
    deploy_receipt(args, "wiring ").await
}

pub(super) async fn deploy_receipt(
    args: &[OsString],
    prefix: &str,
) -> Result<Option<Addresses>, String> {
    let Some(program) = std::env::var_os("PARROT_TEST_APP_BINARY") else {
        return parrot_app::cli::execute(args.to_vec())
            .await
            .map(|_| None)
            .map_err(|e| e.to_string());
    };
    let output = tokio::process::Command::new(program)
        .args(args)
        .output()
        .await
        .unwrap();
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).into_owned());
    }
    let stdout = String::from_utf8(output.stdout).unwrap();
    let receipt = stdout
        .lines()
        .find_map(|line| line.strip_prefix(prefix))
        .map(|json| serde_json::from_str(json).unwrap())
        .unwrap_or_default();
    Ok(Some(receipt))
}

pub(super) async fn exercise(
    args: &[OsString; 7],
    path: &Path,
    original: &AppManifest,
    inventory: &BTreeMap<String, ObservedNode>,
    controller: &Arc<RemoteActorSystem>,
    business: &Arc<RemoteActorSystem>,
) {
    let wire = |from: &str, to: &str| WireSpec {
        from: from.into(),
        to: to.into(),
        qos: "lan".into(),
    };
    let mut manifest = original.clone();
    manifest.wiring = vec![
        wire("counter:/user/reverse", "reader:/user/reader"),
        wire("reader:/user/count", "counter:/user/counter"),
    ];
    let write = |m: &AppManifest| std::fs::write(path, m.to_toml().unwrap()).unwrap();
    let receipt = |m: &AppManifest| {
        AppSupervisor::new(
            m.clone(),
            Arc::new(MemStateStore::default()),
            Arc::new(SystemClock),
        )
        .unwrap()
    };
    let first = controller.component_peer("wasm-node.test").unwrap();
    let second = controller.component_peer("second-node.test").unwrap();
    let mut forbidden = manifest.clone();
    let mut restricted = forbidden.components[0].clone();
    restricted.name = "restricted".into();
    forbidden.components.push(restricted);
    forbidden.wiring[1].to = "restricted:/user/restricted".into();
    write(&forbidden);
    let failure = deploy(args).await.unwrap_err();
    assert!(
        failure.contains("target actor ACL denies the source node"),
        "{failure}"
    );
    assert!(first.status("/_wiring/managed/counter").await.is_err());
    controller
        .stop_component("wasm-node.test", "/user/restricted")
        .await
        .unwrap();
    let mut invalid = manifest.clone();
    invalid
        .wiring
        .push(wire("reader:/user/ungranted", "counter:/user/counter"));
    write(&invalid);
    let failure = deploy(args).await.unwrap_err();
    assert!(failure.contains("explicit actor ACL grant"), "{failure}");
    assert!(
        matches!(
            first.status("/_wiring/managed/counter").await,
            Err(parrot_remote::RemoteError::AdminRejected {
                code: parrot_remote::admin_v2::v2_err::COMPONENT_NOT_FOUND,
                ..
            })
        ),
        "failed manifest exposed the first source"
    );
    assert!(matches!(
        second.status("/_wiring/managed/reader").await,
        Err(parrot_remote::RemoteError::AdminRejected {
            code: parrot_remote::admin_v2::v2_err::COMPONENT_NOT_FOUND,
            ..
        })
    ));
    write(&manifest);
    let cli = deploy(args).await.unwrap();
    let (pass, bindings) = receipt(&manifest)
        .reconcile_remote_with_wiring(controller, inventory)
        .await
        .unwrap();
    assert!(pass.converged);
    assert_eq!(bindings.len(), 2);
    if let Some(cli) = cli {
        assert_eq!(cli, bindings);
    }
    let deadline = Duration::from_secs(3);
    let read = || {
        Box::new(WasmAsk {
            type_key: "counter".into(),
            payload: vec![],
        }) as parrot_api::types::BoxedMessage
    };
    let old = bindings["reader:/user/count"].connect(business).unwrap();
    let supervisor = receipt(&manifest);
    let manual = second
        .bind_wire(parrot_remote::component_instance::ComponentWire {
            source: second
                .resolve_instance(
                    supervisor.deploy_payload(&manifest.components[1]).unwrap(),
                    "/user/reader",
                )
                .await
                .unwrap(),
            alias: "/user/manual".into(),
            target: first
                .resolve_instance(
                    supervisor.deploy_payload(&manifest.components[0]).unwrap(),
                    "/user/counter",
                )
                .await
                .unwrap(),
        })
        .await
        .unwrap()
        .connect(business)
        .unwrap();
    let mut collision = manifest.clone();
    collision.wiring[1].from = "reader:/user/manual".into();
    write(&collision);
    assert!(deploy(args)
        .await
        .unwrap_err()
        .contains("different wiring owner"));
    old.tell(
        Box::new(WasmTell {
            type_key: "bump".into(),
            payload: vec![5],
        }),
        deadline,
    )
    .await
    .unwrap();
    let value = old
        .ask(read(), deadline)
        .await
        .unwrap()
        .downcast::<parrot_node::WasmReply>()
        .unwrap();
    assert_eq!(value.0, 5u64.to_le_bytes());
    let reverse = bindings["counter:/user/reverse"].connect(business).unwrap();
    // Removing the first source's aliases must wait for valid publication
    // on the second node. Exercise the already-issued business address.
    invalid.wiring.remove(0);
    write(&invalid);
    assert!(deploy(args)
        .await
        .unwrap_err()
        .contains("explicit actor ACL grant"));
    assert_eq!(
        reverse
            .ask(
                Box::new(WasmAsk {
                    type_key: "echo".into(),
                    payload: b"still routed".to_vec()
                }),
                deadline
            )
            .await
            .unwrap()
            .downcast::<parrot_node::WasmReply>()
            .unwrap()
            .0,
        b"still routed"
    );
    assert_eq!(
        old.ask(read(), deadline)
            .await
            .unwrap()
            .downcast::<parrot_node::WasmReply>()
            .unwrap()
            .0,
        5u64.to_le_bytes()
    );
    manifest.wiring[1].from = "reader:/user/second".into();
    write(&manifest);
    deploy(args).await.unwrap();
    assert!(matches!(
        old.ask(read(), deadline).await,
        Err(parrot_api::errors::ActorError::ActorNotFound(_))
    ));
    let (_, replacement) = receipt(&manifest)
        .reconcile_remote_with_wiring(controller, inventory)
        .await
        .unwrap();
    assert_eq!(
        replacement["counter:/user/reverse"],
        bindings["counter:/user/reverse"]
    );
    let kept = bindings["counter:/user/reverse"].connect(business).unwrap();
    let second_alias = replacement["reader:/user/second"]
        .connect(business)
        .unwrap();
    assert_eq!(
        second_alias
            .ask(read(), deadline)
            .await
            .unwrap()
            .downcast::<parrot_node::WasmReply>()
            .unwrap()
            .0,
        5u64.to_le_bytes()
    );
    write(original);
    deploy(args).await.unwrap();
    for stale in [kept, second_alias] {
        assert!(matches!(
            stale.ask(read(), deadline).await,
            Err(parrot_api::errors::ActorError::ActorNotFound(_))
        ));
    }
    assert_eq!(
        manual
            .ask(read(), deadline)
            .await
            .unwrap()
            .downcast::<parrot_node::WasmReply>()
            .unwrap()
            .0,
        5u64.to_le_bytes()
    );
    let mut retire = args.clone();
    retire[0] = "retire".into();
    parrot_app::cli::execute(retire.clone()).await.unwrap();

    let mut local = original.clone();
    local.components[1].placement = local.components[0].placement.clone();
    local.wiring = vec![wire("reader:/user/count", "counter:/user/counter")];
    write(&local);
    let cli = deploy(args).await.unwrap();
    let mut supervisor = receipt(&local);
    let (_, addresses) = supervisor
        .reconcile_remote_with_wiring(controller, inventory)
        .await
        .unwrap();
    if let Some(cli) = cli {
        assert_eq!(cli, addresses);
    }
    let local_address = &addresses["reader:/user/count"];
    assert_eq!(local_address.node, "wasm-node.test");
    let alias = local_address.connect(business).unwrap();
    // Publish two source components on one node, then submit a group that
    // clears reader but contains a stale generation for counter.
    let mut together = local.clone();
    together
        .wiring
        .push(wire("counter:/user/reverse", "reader:/user/reader"));
    write(&together);
    deploy(args).await.unwrap();
    let mut both = receipt(&together);
    let (_, active) = both
        .reconcile_remote_with_wiring(controller, inventory)
        .await
        .unwrap();
    assert_eq!(&active["reader:/user/count"], local_address);
    let mut clear = Vec::new();
    for name in ["reader", "counter"] {
        let mut source = first
            .resolve_wiring_source(
                both.deploy_payload(together.component(name).unwrap())
                    .unwrap(),
            )
            .await
            .unwrap();
        if name == "counter" {
            source.generation[0] ^= 1;
        }
        clear.push(parrot_remote::component_instance::ComponentWiring {
            source,
            aliases: BTreeMap::new(),
        });
    }
    assert!(first
        .reconcile_node_wiring(&clear, false)
        .await
        .unwrap_err()
        .to_string()
        .contains("source instance changed"));
    assert_eq!(
        alias
            .ask(read(), deadline)
            .await
            .unwrap()
            .downcast::<parrot_node::WasmReply>()
            .unwrap()
            .0,
        0u64.to_le_bytes()
    );
    let reverse = active["counter:/user/reverse"].connect(business).unwrap();
    assert_eq!(
        reverse
            .ask(
                Box::new(WasmAsk {
                    type_key: "echo".into(),
                    payload: b"group intact".to_vec()
                }),
                deadline
            )
            .await
            .unwrap()
            .downcast::<parrot_node::WasmReply>()
            .unwrap()
            .0,
        b"group intact"
    );
    write(&local);
    deploy(args).await.unwrap();
    let bump = || {
        Box::new(WasmTell {
            type_key: "bump".into(),
            payload: vec![17],
        }) as parrot_api::types::BoxedMessage
    };
    alias.tell(bump(), deadline).await.unwrap();
    assert_eq!(
        alias
            .ask(read(), deadline)
            .await
            .unwrap()
            .downcast::<parrot_node::WasmReply>()
            .unwrap()
            .0,
        17u64.to_le_bytes()
    );
    let target = supervisor.deploy_payload(&local.components[0]).unwrap();
    first
        .prepare_retirement(target.clone())
        .await
        .unwrap()
        .unwrap()
        .retire(deadline)
        .await
        .unwrap();
    first.deploy(target).await.unwrap();
    assert!(matches!(
        alias.ask(read(), deadline).await,
        Err(parrot_api::errors::ActorError::ActorNotFound(_))
    ));
    assert!(matches!(
        alias.tell(bump(), deadline).await,
        Err(parrot_api::errors::ActorError::ActorNotFound(_))
    ));
    let cli = deploy(args).await.unwrap();
    let (_, fresh) = supervisor
        .reconcile_remote_with_wiring(controller, inventory)
        .await
        .unwrap();
    if let Some(cli) = cli {
        assert_eq!(cli, fresh);
    }
    let fresh = &fresh["reader:/user/count"];
    assert_ne!(local_address, fresh);
    assert_eq!(
        fresh
            .connect(business)
            .unwrap()
            .ask(read(), deadline)
            .await
            .unwrap()
            .downcast::<parrot_node::WasmReply>()
            .unwrap()
            .0,
        0u64.to_le_bytes()
    );
    parrot_app::cli::execute(retire.clone()).await.unwrap();
    let mut previous = None::<parrot_remote::component_instance::ComponentInstance>;
    for policy in [
        parrot_app::manifest::InstancePolicy::Pool(2),
        parrot_app::manifest::InstancePolicy::Sharded(2),
    ] {
        local.components[1].instances = policy;
        write(&local);
        let cli = deploy(args).await.unwrap();
        let (_, bindings) = receipt(&local)
            .reconcile_remote_with_wiring(controller, inventory)
            .await
            .unwrap();
        if let Some(cli) = cli {
            assert_eq!(cli, bindings);
        }
        if let Some(stale) = previous.take() {
            assert!(matches!(
                stale.tell(bump(), deadline).await,
                Err(parrot_api::errors::ActorError::ActorNotFound(_))
            ));
        }
        let alias = bindings["reader:/user/count"].connect(business).unwrap();
        alias.tell(bump(), deadline).await.unwrap();
        assert_eq!(
            controller
                .drain_component("wasm-node.test", "/user/reader-0", deadline)
                .await
                .unwrap(),
            (1, 0)
        );
        alias.tell(bump(), deadline).await.unwrap();
        let value = alias
            .ask(read(), deadline)
            .await
            .unwrap()
            .downcast::<parrot_node::WasmReply>()
            .unwrap();
        assert_eq!(value.0, 34u64.to_le_bytes());
        parrot_app::cli::execute(retire.clone()).await.unwrap();
        assert!(matches!(
            alias.ask(read(), deadline).await,
            Err(parrot_api::errors::ActorError::ActorNotFound(_))
        ));
        previous = Some(alias);
    }
    write(original);
}
