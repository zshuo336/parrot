// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_api::errors::ActorError;
use parrot_node::{NInc, NTotal};
use parrot_remote::component_instance::ComponentInstance;
use std::{ffi::OsString, fs, os::unix::process::ExitStatusExt, path::Path};

const ENTRY: &str = "second-node.test";
const TARGET: &str = "wasm-node.test";
const ALIAS: &str = "reader:/user/count";
const LIMIT: Duration = Duration::from_secs(15);

fn configure_cli(dir: &Path, entry: &NodeAddr, target: &NodeAddr) {
    fs::write(
        dir.join("controller.toml"),
        format!(
            r#"
[remote.node]
node_id = "operator.test"
scheme = "tcp"
bind = "127.0.0.1:0"
seeds = ["tcp://{ENTRY}@{}", "tcp://{TARGET}@{}"]
[remote.security]
mode = "mtls"
cert_path = "{d}/operator.test.crt"
key_path = "{d}/operator.test.key"
ca_path = "{d}/ca.pem"
"#,
            entry.addr,
            target.addr,
            d = dir.display()
        ),
    )
    .unwrap();
}

async fn write(target: &ComponentInstance, value: u64) -> Result<u64, ActorError> {
    let reply = target.ask(Box::new(NInc(value)), LIMIT).await?;
    Ok(reply.downcast::<NTotal>().unwrap().0)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires the separately built parrot-app executable (PARROT_TEST_APP_BINARY)"]
async fn entry_crash_after_business_commit() {
    assert!(std::env::var_os("PARROT_TEST_APP_BINARY").is_some());
    let temp = Temp::new();
    let dir = &temp.0;
    let issue = issue_credentials(&temp);
    for id in [ENTRY, TARGET, "operator.test"] {
        issue(id);
    }
    let business = RemoteActorSystem::new(
        RemoteConfig::tcp("ordinary.test", None).with_mtls(issue("ordinary.test"), []),
        Arc::new(Empty),
    )
    .unwrap();
    fs::write(
        dir.join("target.toml"),
        format!(
            r#"
[remote.node]
node_id = "{TARGET}"
scheme = "tcp"
bind = "127.0.0.1:0"
[remote.security]
mode = "mtls"
admin_nodes = ["operator.test"]
cert_path = "{d}/{TARGET}.crt"
key_path = "{d}/{TARGET}.key"
ca_path = "{d}/ca.pem"
[remote.security.actor_acl]
"/user/counter" = ["{ENTRY}"]
"#,
            d = dir.display()
        ),
    )
    .unwrap();
    let (mut ledger, target) =
        mirror_ledger::start_configured_ledger(dir, &std::env::current_exe().unwrap(), TARGET)
            .await;
    let (mut ingress, entry) = start_node(&temp, ENTRY, "tcp", Some(&target)).await;
    configure_cli(dir, &entry, &target);
    fs::write(dir.join("inventory.toml"), format!(
        "[\"{ENTRY}\"]\nengine='parrot'\nrole='entry'\nrealm=''\nlabels=[]\n[\"{TARGET}\"]\nengine='parrot'\nrole='storage'\nrealm=''\nlabels=[]\n"
    )).unwrap();
    fs::write(
        dir.join("app.toml"),
        r#"
name='cli-business-ledger'
version='1.0.0'
[[components]]
name='counter'
engine='parrot'
placement={role='storage'}
artifact={Props={factory='test.mirror.ledger'}}
[[components]]
name='reader'
engine='parrot'
placement={role='entry'}
artifact={Props={factory='deploy.counter'}}
deps=['counter']
[[wiring]]
from='reader:/user/count'
to='counter:/user/counter'
qos='lan'
"#,
    )
    .unwrap();
    let args = |command: &str, journal: &str| -> Vec<OsString> {
        vec![
            command.into(),
            "--config".into(),
            dir.join("controller.toml").into(),
            "--inventory".into(),
            dir.join("inventory.toml").into(),
            "--manifest".into(),
            dir.join("app.toml").into(),
            "--journal".into(),
            dir.join(journal).into(),
        ]
    };
    let receipt = |command, journal| async move {
        manifest_wiring::deploy_receipt(&args(command, journal), "entrypoints ").await
    };
    business.start().await.unwrap();
    business.connect(&entry).await.unwrap();
    fs::create_dir(dir.join("old")).unwrap();
    receipt("stage", "old").await.unwrap();
    let first = &receipt("activate", "old").await.unwrap().unwrap()[ALIAS];
    assert_eq!(first.node, ENTRY);
    let original = first.connect(&business).unwrap();
    assert_eq!(write(&original, 37).await.unwrap(), 37);
    fs::write(dir.join("hold-after-sync"), []).unwrap();
    fs::write(dir.join("release"), []).unwrap();
    let inflight = tokio::spawn({
        let handle = original.clone();
        async move { write(&handle, 41).await }
    });
    mirror_ledger::wait_file(&dir.join("synced")).await;
    assert_eq!(fs::read_to_string(dir.join("ledger")).unwrap(), "37\n41\n");
    assert!(!inflight.is_finished());
    ingress.start_kill().unwrap();
    assert_eq!(ingress.wait().await.unwrap().signal(), Some(9));
    let lost = tokio::time::timeout(LIMIT, inflight)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    eprintln!("entry killed after ledger sync; client received {lost:?}");
    assert!(
        matches!(lost, ActorError::InternalError(ref message) if message == "remote connection lost")
    );
    fs::write(dir.join("return"), []).unwrap();
    let (mut replacement, next) = start_node(&temp, ENTRY, "tcp", Some(&target)).await;
    configure_cli(dir, &next, &target);
    business.connect(&next).await.unwrap();
    let rejected = receipt("activate", "old").await.unwrap_err();
    let missing = parrot_remote::admin_v2::v2_err::COMPONENT_NOT_FOUND;
    assert!(
        rejected.contains(&format!(
            "stage reader on {ENTRY}: stage failed: {missing:#06x}"
        )),
        "{rejected}"
    );
    receipt("retire", "old").await.unwrap();
    fs::create_dir(dir.join("new")).unwrap();
    receipt("stage", "new").await.unwrap();
    let second = &receipt("activate", "new").await.unwrap().unwrap()[ALIAS];
    assert_eq!(second.node, first.node);
    assert_eq!(second.path, first.path);
    assert_ne!(second.generation, first.generation);
    eprintln!(
        "entry {} generations {:?} -> {:?}",
        first.path, first.generation, second.generation
    );
    // Reconnect the serialized old receipt over the healthy new TCP session.
    let stale = first.connect(&business).unwrap();
    assert!(matches!(
        write(&stale, 47).await,
        Err(ActorError::ActorNotFound(_))
    ));
    let current = second.connect(&business).unwrap();
    assert_eq!(write(&current, 53).await.unwrap(), 53);
    receipt("retire", "new").await.unwrap();
    assert!(matches!(
        write(&current, 59).await,
        Err(ActorError::ActorNotFound(_))
    ));
    business.shutdown().await.unwrap();
    stop_node(&mut replacement, "restarted entry").await;
    fs::write(dir.join("finish"), []).unwrap();
    assert!(tokio::time::timeout(LIMIT, ledger.wait())
        .await
        .unwrap()
        .unwrap()
        .success());
    let records = fs::read_to_string(dir.join("ledger")).unwrap();
    assert_eq!(records, "37\n41\n53\n");
    eprintln!("old activation: {rejected}; final durable ledger: {records:?}");
}
