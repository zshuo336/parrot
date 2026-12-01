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
    superseded_publication(binary, &args, &plan, controller, &first).await;
    args[0] = "retire".into();
    deploy(&args).await.unwrap();
}

async fn superseded_publication(
    binary: &std::ffi::OsStr,
    args: &[OsString],
    plan: &AppSupervisor,
    controller: &Arc<RemoteActorSystem>,
    retained_entry: &parrot_remote::component_instance::ComponentInstance,
) {
    use parrot_remote::admin_v2::WiringPhase;
    let checkpoint = Path::new(&args[8]).with_file_name("parallel-activation");
    std::fs::create_dir(&checkpoint).unwrap();
    let record = checkpoint.join("stage.json");
    std::fs::copy(Path::new(&args[8]).join("stage.json"), &record).unwrap();
    let mut primary = args.to_vec();
    primary[8] = checkpoint.into_os_string();
    let (mut output, writer) = full_output();
    let child = tokio::process::Command::new(binary)
        .args(primary)
        .stdout(writer)
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let reader = controller.component_peer("second-node.test").unwrap();
    let counter = controller.component_peer("wasm-node.test").unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if counter.status("/_wiring/held/counter").await.is_ok()
                && matches!(
                    reader.status("/_wiring/held/reader").await,
                    Err(parrot_remote::RemoteError::AdminRejected {
                        code: parrot_remote::admin_v2::v2_err::COMPONENT_NOT_FOUND,
                        ..
                    })
                )
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("primary did not publish its first participant");
    let saved = std::fs::read(&record).unwrap();
    let pending: serde_json::Value = serde_json::from_slice(&saved).unwrap();
    let prior: [u8; 16] = serde_json::from_value(pending["activation"]["id"].clone()).unwrap();
    let next_sequence = u64::from_be_bytes(prior[..8].try_into().unwrap())
        .checked_add(1)
        .unwrap();
    let mut next = *uuid::Uuid::new_v4().as_bytes();
    next[..8].copy_from_slice(&next_sequence.to_be_bytes());
    let reader_spec = plan
        .deploy_payload(plan.desired().component("reader").unwrap())
        .unwrap();
    let source = reader
        .resolve_wiring_source(reader_spec.clone())
        .await
        .unwrap();
    let target = counter
        .resolve_wire_target(
            plan.deploy_payload(plan.desired().component("counter").unwrap())
                .unwrap(),
            "/user/counter",
            &source.node,
        )
        .await
        .unwrap();
    let changed = [ComponentWiring {
        source,
        aliases: BTreeMap::from([("/user/count".into(), target)]),
    }];
    reader
        .activate_node_wiring(&changed, next, WiringPhase::Hold)
        .await
        .unwrap();
    reader
        .activate_node_wiring(&changed, next, WiringPhase::Publish)
        .await
        .unwrap();
    let drain =
        tokio::task::spawn_blocking(move || std::io::copy(&mut output, &mut std::io::sink()));
    let result = tokio::time::timeout(Duration::from_secs(20), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    drain.await.unwrap().unwrap();
    assert!(
        !result.status.success(),
        "superseded CLI reported successful activation"
    );
    let error = String::from_utf8_lossy(&result.stderr);
    assert!(
        error.contains("confirm activation on second-node.test") && error.contains("does not own"),
        "{error}"
    );
    assert_eq!(std::fs::read(&record).unwrap(), saved);
    assert!(matches!(
        reader
            .resolve_instance(reader_spec, "/wiring/reader/second")
            .await,
        Err(parrot_remote::RemoteError::AdminRejected {
            code: parrot_remote::admin_v2::v2_err::COMPONENT_NOT_FOUND,
            ..
        })
    ));
    assert_eq!(
        switch::call(retained_entry, "counter", &[]).await.unwrap(),
        13u64.to_le_bytes()
    );
    println!("superseded live CLI refused completion; pending record preserved; successor alias removal retained; fixed entry reads 13");
}
