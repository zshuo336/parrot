// SPDX-License-Identifier: AGPL-3.0-only
use super::{
    mirror_generation::{deploy_and_observe, reconcile, SOURCE, TARGET},
    mirror_ledger::{increment, ledger_manifest, start_configured_ledger, wait_file},
    *,
};
use parrot_app::orchestrator::{FileStateStore, MirrorSupervisor, SystemClock};
use parrot_remote::mirror_control::{MirrorControl, MirrorControlReply, MirrorSessionPhase};
use std::{fs, path::Path, process::Stdio};
use tokio::process::{Child, Command};

async fn node(
    root: &Path,
    name: &str,
    binary: &Path,
    seed: Option<&NodeAddr>,
) -> (Child, NodeAddr) {
    let dir = root.join(name);
    fs::create_dir_all(&dir).unwrap();
    let seeds = seed
        .map(|a| format!("seeds=['tcp://{}@{}']", a.node_id, a.addr))
        .unwrap_or_default();
    fs::write(dir.join("target.toml"),format!("[remote.node]\nnode_id='{name}'\nscheme='tcp'\nbind='127.0.0.1:0'\n{seeds}\n[remote.security]\nmode='insecure-development'\n")).unwrap();
    start_configured_ledger(&dir, binary, name).await
}
fn cli(journal: &Path, op: &str) -> Command {
    let mut cmd = Command::new(std::env::var_os("PARROT_TEST_UPGRADE_CLI").unwrap());
    cmd.kill_on_drop(true)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .arg(op)
        .arg("--directory")
        .arg(journal)
        .args(["--app", "slow-ledger"]);
    cmd
}
async fn json(cmd: &mut Command) -> serde_json::Value {
    let out = tokio::time::timeout(Duration::from_secs(25), cmd.output())
        .await
        .unwrap()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}
async fn fails(cmd: &mut Command, reason: &str) {
    let out = tokio::time::timeout(Duration::from_secs(25), cmd.output())
        .await
        .unwrap()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains(reason),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
fn config(root: &Path, source: &NodeAddr, target: &NodeAddr) -> PathBuf {
    let file = root.join("operator.toml");
    fs::write(&file,format!("[remote.node]\nnode_id='upgrade.test'\nscheme='tcp'\nbind='127.0.0.1:0'\nseeds=['tcp://{}@{}','tcp://{}@{}']\n[remote.security]\nmode='insecure-development'\n",source.node_id,source.addr,target.node_id,target.addr)).unwrap();
    file
}
#[tokio::test]
#[ignore = "requires PARROT_TEST_UPGRADE_CLI and PARROT_TEST_PRE_UPGRADE_LEDGER"]
async fn old_nodes_without_history_upgrade_with_live_retirement_proofs() {
    exercise(false).await;
}
#[tokio::test]
#[ignore = "requires PARROT_TEST_UPGRADE_CLI and PARROT_TEST_PRE_UPGRADE_LEDGER"]
async fn lost_old_source_retains_original_session_across_reopened_commands() {
    exercise(true).await;
}

async fn exercise(lost: bool) {
    let temp = Temp::new();
    let old = PathBuf::from(std::env::var_os("PARROT_TEST_PRE_UPGRADE_LEDGER").unwrap());
    let new = std::env::current_exe().unwrap();
    let old_root = temp.0.join("old");
    let new_root = temp.0.join("new");
    let (mut target, taddr) = node(&old_root, TARGET, &old, None).await;
    let (mut source, saddr) = node(&old_root, SOURCE, &old, Some(&taddr)).await;
    let controller_config = config(&temp.0, &saddr, &taddr);
    let client = RemoteActorSystem::new(
        RemoteConfig::tcp("observer.test", None).with_insecure_development(),
        Arc::new(Empty),
    )
    .unwrap();
    client.start().await.unwrap();
    client.connect(&taddr).await.unwrap();
    client.connect(&saddr).await.unwrap();
    let mut manifest = ledger_manifest();
    manifest.mirrors[0].delivery_timeout_ms = 30000;
    let observed = deploy_and_observe(&client, &manifest, &[SOURCE, TARGET, TARGET]).await;
    let dir = temp.0.join("journal");
    fs::create_dir(&dir).unwrap();
    let open = || {
        MirrorSupervisor::open(
            &dir,
            manifest.clone(),
            Arc::new(SystemClock),
            Default::default(),
        )
    };
    let mut controller = open().unwrap();
    reconcile(&mut controller, &observed, &client).await;
    let original = controller.responsibilities()[SOURCE].clone();
    assert_eq!(
        original.policies[0].shadow_path,
        format!("parrot://{TARGET}/user/ledger")
    );
    drop(controller);
    assert_eq!(increment(&client, SOURCE, "reader", 41).await, 41);
    let ledger = old_root.join(TARGET);
    wait_file(&ledger.join("handling")).await;
    assert!(!old_root.join(SOURCE).join("receipts").exists() && !ledger.join("receipts").exists());
    let prepare = || {
        let mut cmd = cli(&dir, "prepare-mirror-upgrade");
        cmd.arg("--config").arg(&controller_config);
        cmd
    };
    let resume = |revision: u64| {
        let mut cmd = cli(&dir, "resume-mirror-upgrade");
        cmd.arg("--revision").arg(revision.to_string());
        cmd
    };
    if lost {
        source.kill().await.unwrap();
        source.wait().await.unwrap();
        let (mut replacement, address) = node(&new_root, SOURCE, &new, Some(&taddr)).await;
        config(&temp.0, &address, &taddr);
        fs::write(ledger.join("release"), []).unwrap();
        for _ in 0..2 {
            fails(&mut prepare(), SOURCE).await;
            let state = json(&mut cli(&dir, "inspect-mirror-upgrade")).await;
            assert_eq!(state["held"], true);
            assert_eq!(
                state["responsibilities"][SOURCE]["session"],
                serde_json::json!(original.session)
            );
            fails(
                &mut resume(state["revision"].as_u64().unwrap()),
                "still require retirement",
            )
            .await;
            assert!(FileStateStore::open(&dir, Default::default()).is_err());
        }
        let held = json(&mut cli(&dir, "inspect-mirror-upgrade")).await;
        let cancelled = json(
            cli(&dir, "cancel-mirror-upgrade").args(["--revision", &held["revision"].to_string()]),
        )
        .await;
        assert_eq!(cancelled["resumed"], false);
        let restored = open().unwrap();
        assert_eq!(
            serde_json::to_value(restored.responsibilities()).unwrap(),
            held["responsibilities"]
        );
        drop(restored);
        replacement.kill().await.unwrap();
        replacement.wait().await.unwrap();
    } else {
        let mut preparing = prepare().spawn().unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(status) = preparing.try_wait().unwrap() {
                    panic!("prepare exited before fencing source: {status}");
                }
                if matches!(
                    client
                        .control_mirror(
                            SOURCE,
                            MirrorControl::Status {
                                session: original.session
                            }
                        )
                        .await
                        .unwrap(),
                    MirrorControlReply::Session {
                        phase: MirrorSessionPhase::Closing,
                        ..
                    }
                ) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        preparing.kill().await.unwrap();
        preparing.wait().await.unwrap();
        assert!(open().is_err());
        let state = json(&mut cli(&dir, "inspect-mirror-upgrade")).await;
        assert_eq!(
            state["responsibilities"][SOURCE]["session"],
            serde_json::json!(original.session)
        );
        assert_eq!(fs::read_to_string(ledger.join("ledger")).unwrap(), "");
        fs::write(ledger.join("release"), []).unwrap();
        let result = json(&mut prepare()).await;
        let revision = result["prepared_revision"].as_u64().unwrap();
        assert_eq!(json(&mut prepare()).await, result);
        assert_eq!(result["remaining_responsibilities"], 0);
        assert!(open().is_err());
        fails(&mut resume(revision - 1), "revision mismatch").await;
        assert_eq!(fs::read_to_string(ledger.join("ledger")).unwrap(), "41\n");
        source.kill().await.unwrap();
        source.wait().await.unwrap();
        target.kill().await.unwrap();
        target.wait().await.unwrap();
        let (mut next_target, next_taddr) = node(&new_root, TARGET, &new, None).await;
        let (mut next_source, next_saddr) = node(&new_root, SOURCE, &new, Some(&next_taddr)).await;
        client.connect(&next_taddr).await.unwrap();
        client.connect(&next_saddr).await.unwrap();
        assert_eq!(json(&mut resume(revision)).await["resumed"], true);
        let mut restored = open().unwrap();
        assert_eq!(
            restored.desired().to_toml().unwrap(),
            manifest.to_toml().unwrap()
        );
        let next = deploy_and_observe(&client, &manifest, &[SOURCE, TARGET, TARGET]).await;
        reconcile(&mut restored, &next, &client).await;
        assert_ne!(
            restored.responsibilities()[SOURCE].session,
            original.session
        );
        assert_eq!(increment(&client, SOURCE, "reader", 53).await, 53);
        tokio::time::timeout(Duration::from_secs(10), async {
            while fs::read_to_string(new_root.join(TARGET).join("ledger")).unwrap() != "53\n" {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        next_source.kill().await.unwrap();
        next_source.wait().await.unwrap();
        next_target.kill().await.unwrap();
        next_target.wait().await.unwrap();
        eprintln!("prepared_revision={revision} old_ledger=41 new_ledger=53");
    }
    if lost {
        target.kill().await.unwrap();
        target.wait().await.unwrap();
    }
    client.shutdown().await.unwrap();
}
