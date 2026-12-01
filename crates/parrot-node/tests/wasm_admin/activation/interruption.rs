// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_app::orchestrator::{AppSupervisor, MemStateStore, SystemClock};
use parrot_remote::component_instance::ComponentWiring;
use std::{collections::BTreeMap, io::Write, os::fd::OwnedFd, os::unix::net::UnixStream};

// Keep the controller blocked when it reports the first remote publication.
// No production delay, signal handler or test-specific environment is used.
pub(super) fn full_output() -> (UnixStream, std::process::Stdio) {
    let (reader, mut writer) = UnixStream::pair().unwrap();
    writer.set_nonblocking(true).unwrap();
    for bytes in [&[0u8; 4096][..], &[0u8][..]] {
        loop {
            match writer.write(bytes) {
                Ok(n) => assert!(n > 0),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("fill output socket: {e}"),
            }
        }
    }
    writer.set_nonblocking(false).unwrap();
    (reader, OwnedFd::from(writer).into())
}

pub(super) async fn exercise(
    binary: &std::ffi::OsStr,
    original: &[OsString],
    dir: &Path,
    mut manifest: AppManifest,
    controller: &Arc<RemoteActorSystem>,
    business: &Arc<RemoteActorSystem>,
) {
    manifest.wiring.push(WireSpec {
        from: "counter:/user/reverse".into(),
        to: "reader:/user/reader".into(),
        qos: "lan".into(),
    });
    let path = dir.join("two-sources.toml");
    std::fs::write(&path, manifest.to_toml().unwrap()).unwrap();
    let journal = dir.join("two-source-journal");
    std::fs::create_dir(&journal).unwrap();
    let mut args = original.to_vec();
    args[0] = "stage".into();
    args[6] = path.into_os_string();
    args[8] = journal.clone().into_os_string();
    deploy(&args).await.unwrap();
    let plan = AppSupervisor::new(
        manifest.clone(),
        Arc::new(MemStateStore::default()),
        Arc::new(SystemClock),
    )
    .unwrap();
    let counter = controller.component_peer("wasm-node.test").unwrap();
    let reader = controller.component_peer("second-node.test").unwrap();
    let spec = plan
        .deploy_payload(manifest.component("counter").unwrap())
        .unwrap();
    let retirement = counter
        .prepare_retirement(spec.clone())
        .await
        .unwrap()
        .unwrap();
    let source = counter.resolve_wiring_source(spec.clone()).await.unwrap();
    let old = counter
        .resolve_wire_target(spec.clone(), "/user/counter", &source.node)
        .await
        .unwrap();
    let previous = ComponentWiring {
        source: source.clone(),
        aliases: BTreeMap::from([("/user/reverse".into(), old)]),
    };
    counter.reconcile_wiring(previous.clone()).await.unwrap();
    let entry = counter
        .resolve_instance(spec, "/wiring/counter/reverse")
        .await
        .unwrap()
        .connect(business)
        .unwrap();
    assert_eq!(
        switch::call(&entry, "counter", &[]).await.unwrap(),
        0u64.to_le_bytes()
    );

    args[0] = "activate".into();
    let (_reader, output) = full_output();
    let mut process = tokio::process::Command::new(binary)
        .args(&args)
        .stdout(output)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            assert!(
                process.try_wait().unwrap().is_none(),
                "controller exited before publication"
            );
            if reader.status("/_wiring/managed/reader").await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("first node did not publish");
    process.kill().await.unwrap();
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(process.wait().await.unwrap().signal(), Some(libc::SIGKILL));
    assert!(
        matches!(
            switch::call(&entry, "counter", &[]).await,
            Err(parrot_api::errors::ActorError::ActorNotFound(_))
        ),
        "second source still serves a version after controller interruption"
    );
    assert!(counter
        .reconcile_wiring(previous.clone())
        .await
        .unwrap_err()
        .to_string()
        .contains("held for activation"));
    let load = || {
        serde_json::from_slice::<serde_json::Value>(
            &std::fs::read(journal.join("stage.json")).unwrap(),
        )
        .unwrap()
    };
    assert_eq!(
        load()["activation"]["sources"],
        serde_json::json!(["counter", "reader"])
    );
    let decision = serde_json::from_value(load()["activation"]["id"].clone()).unwrap();
    let pending = std::fs::read(journal.join("stage.json")).unwrap();
    let mut retire = args.clone();
    retire[0] = "retire".into();
    let error = deploy(&retire).await.unwrap_err();
    assert!(error.contains("finish the pending activation"), "{error}");
    let error = retirement
        .retire(Duration::from_secs(3))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("held for activation"), "{error}");
    let separate = deploy(&retire[..7]).await.unwrap_err();
    assert!(
        separate.contains("counter on wasm-node.test: wiring is held for activation"),
        "{separate}"
    );
    assert_eq!(std::fs::read(journal.join("stage.json")).unwrap(), pending);
    println!("retirement refused: pending journal, previously issued SDK receipt, independent manifest preflight");
    let next_target = reader
        .resolve_wire_target(
            plan.deploy_payload(manifest.component("reader").unwrap())
                .unwrap(),
            "/user/reader",
            &source.node,
        )
        .await
        .unwrap();
    let group = [ComponentWiring {
        source,
        aliases: BTreeMap::from([("/user/reverse".into(), next_target)]),
    }];
    let first = reader
        .resolve_instance(
            plan.deploy_payload(manifest.component("reader").unwrap())
                .unwrap(),
            "/wiring/reader/count",
        )
        .await
        .unwrap()
        .connect(business)
        .unwrap();
    first
        .tell(
            Box::new(WasmTell {
                type_key: "bump".into(),
                payload: vec![13],
            }),
            Duration::from_secs(3),
        )
        .await
        .unwrap();
    assert_eq!(
        switch::call(&first, "counter", &[]).await.unwrap(),
        13u64.to_le_bytes()
    );
    let receipt = deploy(&args).await.unwrap().unwrap();
    assert_eq!(receipt.len(), 3);
    assert!(load().get("activation").is_none());
    use parrot_remote::admin_v2::WiringPhase;
    let prior_value = switch::call(&entry, "counter", &[]).await.unwrap();
    assert_eq!(prior_value, 0u64.to_le_bytes());
    let late = counter.reconcile_wiring(previous).await;
    let value = switch::call(&entry, "counter", &[]).await.unwrap();
    assert_eq!(
        value, prior_value,
        "late controller redirected the live entry"
    );
    assert!(late
        .unwrap_err()
        .to_string()
        .contains("requires an ordered activation"));
    let mut clear = group.clone();
    clear[0].aliases.clear();
    let error = counter
        .reconcile_node_wiring(&clear, false)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("requires an ordered activation"),
        "{error}"
    );
    let same = counter.reconcile_node_wiring(&group, false).await.unwrap();
    assert_eq!(
        same["counter:/user/reverse"],
        receipt["counter:/user/reverse"]
    );
    // The unordered no-op must retain the decision receipt for a recovering controller.
    assert_eq!(
        counter
            .activate_node_wiring(&group, decision, WiringPhase::Publish)
            .await
            .unwrap(),
        same
    );
    println!("late replacement and clear refused; fixed entry still reads 0; independent counter reads 13; matching replay preserved the decision");
    counter
        .activate_node_wiring(&group, decision, WiringPhase::Hold)
        .await
        .unwrap();
    assert_eq!(
        switch::call(&entry, "echo", b"recovered").await.unwrap(),
        b"recovered"
    );
    assert_eq!(
        switch::call(&first, "counter", &[]).await.unwrap(),
        13u64.to_le_bytes()
    );
    assert_eq!(deploy(&args).await.unwrap().unwrap(), receipt);
    assert!(counter
        .activate_node_wiring(&group, decision, WiringPhase::Hold)
        .await
        .unwrap_err()
        .to_string()
        .contains("stale activation decision"));
    assert!(counter
        .activate_node_wiring(&group, decision, WiringPhase::Publish)
        .await
        .is_err());
    assert_eq!(
        switch::call(&entry, "echo", b"still current")
            .await
            .unwrap(),
        b"still current"
    );
    args[0] = "retire".into();
    deploy(&args).await.unwrap();
}
