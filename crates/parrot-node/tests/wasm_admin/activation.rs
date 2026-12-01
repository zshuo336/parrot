// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use manifest_wiring::deploy;
use parrot_app::{AppManifest, WireSpec};
use std::{ffi::OsString, path::Path};

pub(super) async fn exercise(
    original: &[OsString; 7],
    dir: &Path,
    live: &AppManifest,
    controller: &Arc<RemoteActorSystem>,
    business: &Arc<RemoteActorSystem>,
) {
    let path = dir.join("activate.toml");
    let mut manifest = live.clone();
    manifest.version = "2.0.0".into();
    manifest.wiring.push(WireSpec {
        from: "reader:/user/count".into(),
        to: "counter:/user/counter".into(),
        qos: "lan".into(),
    });
    std::fs::write(&path, manifest.to_toml().unwrap()).unwrap();
    let journal = dir.join("activation-journal");
    std::fs::create_dir(&journal).unwrap();
    let mut args = original.to_vec();
    args[6] = path.into_os_string();
    args[0] = "activate".into();
    assert!(deploy(&args)
        .await
        .unwrap_err()
        .contains("requires --journal"));
    args.extend(["--journal".into(), journal.clone().into_os_string()]);
    assert!(deploy(&args)
        .await
        .unwrap_err()
        .contains("missing candidate journal"));
    args[0] = "stage".into();
    deploy(&args).await.unwrap();
    let reader = controller.component_peer("second-node.test").unwrap();
    let counter = controller.component_peer("wasm-node.test").unwrap();
    let absent = |result| {
        matches!(
            result,
            Err(parrot_remote::RemoteError::AdminRejected {
                code: parrot_remote::admin_v2::v2_err::COMPONENT_NOT_FOUND,
                ..
            })
        )
    };
    assert!(absent(reader.status("/_wiring/managed/reader").await));
    args[0] = "activate".into();
    let mut wrong = args.clone();
    let foreign = dir.join("wrong-generation");
    std::fs::create_dir(&foreign).unwrap();
    let mut record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(journal.join("stage.json")).unwrap()).unwrap();
    record["generations"]["counter"] = serde_json::to_value([0u8; 16]).unwrap();
    std::fs::write(
        foreign.join("stage.json"),
        serde_json::to_vec(&record).unwrap(),
    )
    .unwrap();
    wrong[8] = foreign.into_os_string();
    assert!(deploy(&wrong)
        .await
        .unwrap_err()
        .contains("generations have changed"));
    assert!(absent(reader.status("/_wiring/managed/reader").await));

    let receipt = deploy(&args).await.unwrap();
    assert_eq!(
        reader.status("/_wiring/managed/reader").await.unwrap()[0].version,
        "2.0.0"
    );
    assert_eq!(deploy(&args).await.unwrap(), receipt);
    if let Some(addresses) = &receipt {
        let address = addresses["reader:/user/count"].connect(business).unwrap();
        address
            .tell(
                Box::new(WasmTell {
                    type_key: "bump".into(),
                    payload: vec![29],
                }),
                Duration::from_secs(3),
            )
            .await
            .unwrap();
        let current = address
            .ask(
                Box::new(WasmAsk {
                    type_key: "counter".into(),
                    payload: vec![],
                }),
                Duration::from_secs(3),
            )
            .await
            .unwrap()
            .downcast::<parrot_node::WasmReply>()
            .unwrap();
        assert_eq!(current.0, 29u64.to_le_bytes());
    }
    args[0] = "retire".into();
    deploy(&args).await.unwrap();
    args[0] = "activate".into();
    assert!(deploy(&args).await.unwrap_err().contains("counter"));
    assert!(absent(counter.status("/user/counter").await));
    assert!(absent(reader.status("/user/reader").await));
    let mut fresh = args[..7].to_vec();
    fresh[0] = "stage".into();
    deploy(&fresh).await.unwrap();
    assert!(deploy(&args).await.unwrap_err().contains("counter"));
    assert!(absent(reader.status("/_wiring/managed/reader").await));
    fresh[0] = "retire".into();
    deploy(&fresh).await.unwrap();
}
