// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_app::{AppManifest, ArtifactRef};
use std::{ffi::OsString, path::Path};

pub(super) async fn exercise(
    args: &[OsString; 7],
    dir: &Path,
    live: &AppManifest,
    admin: &Arc<RemoteActorSystem>,
    live_counter: &BoxedActorRef,
) {
    let mut args = args.clone();
    args[0] = "stage".into();
    let mut config: toml::Table = std::fs::read_to_string(&args[2]).unwrap().parse().unwrap();
    let seeds = config["remote"]["node"]["seeds"].as_array_mut().unwrap();
    seeds.retain(|s| s.as_str().unwrap().contains("://second-node.test@"));
    assert_eq!(seeds.len(), 1);
    args[2] = dir.join("candidate-controller.toml").into_os_string();
    std::fs::write(&args[2], toml::to_string(&config).unwrap()).unwrap();
    args[4] = dir.join("candidate-inventory.toml").into_os_string();
    std::fs::write(
        &args[4],
        "[\"second-node.test\"]\nengine='parrot'\nrole='candidate'\nrealm=''\nlabels=[]\n",
    )
    .unwrap();
    args[6] = dir.join("candidate.toml").into_os_string();
    let mut candidate = live.clone();
    candidate.version = "2.0.0".into();
    for spec in &mut candidate.components {
        spec.placement.role = Some("candidate".into());
    }
    candidate.components[1].name = "candidate-probe".into();
    let mut bad = candidate.clone();
    let ArtifactRef::Wasm { digest, .. } = &mut bad.components[1].artifact else {
        unreachable!()
    };
    *digest = format!("sha256:{}", "00".repeat(32));
    std::fs::write(&args[6], bad.to_toml().unwrap()).unwrap();
    let error = manifest_wiring::deploy(&args).await.unwrap_err();
    assert!(
        error.contains("stage candidate-probe") && error.to_lowercase().contains("digest"),
        "{error}"
    );
    let peer = admin.component_peer("second-node.test").unwrap();
    assert!(matches!(
        peer.status("/user/counter").await,
        Err(parrot_remote::RemoteError::AdminRejected {
            code: parrot_remote::admin_v2::v2_err::COMPONENT_NOT_FOUND,
            ..
        })
    ));
    assert_eq!(ask(live_counter, "counter", &[]).await, 7u64.to_le_bytes());

    std::fs::write(&args[6], candidate.to_toml().unwrap()).unwrap();
    manifest_wiring::deploy(&args).await.unwrap();
    let staged: BoxedActorRef = Box::new(
        admin
            .remote_ref("parrot://second-node.test/user/counter")
            .unwrap(),
    );
    staged
        .ask(WasmTell {
            type_key: "bump".into(),
            payload: vec![11],
        })
        .await
        .unwrap();
    let error = manifest_wiring::deploy(&args).await.unwrap_err();
    assert!(error.contains("already owned"), "{error}");
    assert_eq!(ask(&staged, "counter", &[]).await, 11u64.to_le_bytes());
    assert_eq!(ask(live_counter, "counter", &[]).await, 7u64.to_le_bytes());
    args[0] = "retire".into();
    manifest_wiring::deploy(&args).await.unwrap();
    assert_eq!(ask(live_counter, "counter", &[]).await, 7u64.to_le_bytes());
}
