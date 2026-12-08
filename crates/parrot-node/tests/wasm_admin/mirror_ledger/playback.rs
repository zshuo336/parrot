// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_remote::mirror_control::MirrorPlaybackScope;
use serde_json::{json, Value};
#[path = "response_loss.rs"]
mod response_loss;

async fn control(dir: &Path, identity: &str, command: &[&str]) -> Result<Value, String> {
    let config = dir.join(format!("{identity}.toml"));
    let scope = dir.join("source.json");
    let mut args = vec![
        "mirror-debug",
        "--config",
        config.to_str().unwrap(),
        "--source-scope",
        scope.to_str().unwrap(),
    ];
    args.extend_from_slice(command);
    let mut process = if let Some(binary) = std::env::var_os("PARROT_TEST_APP_BINARY") {
        let mut process = tokio::process::Command::new(binary);
        process.args(&args);
        process
    } else {
        let mut process = tokio::process::Command::new(std::env::current_exe().unwrap());
        process
            .args([
                "--exact",
                "mirror_ledger::playback::controls_only_the_selected_source_revision",
                "--test-threads=1",
                "--nocapture",
            ])
            .env(
                "PARROT_PLAYBACK_TEST_ARGS",
                serde_json::to_string(&args).unwrap(),
            );
        process
    };
    let output = process.kill_on_drop(true).output().await.unwrap();
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).into_owned());
    }
    let stdout = String::from_utf8(output.stdout).unwrap();
    let row: Value =
        serde_json::from_str(stdout.lines().find(|line| line.starts_with('{')).unwrap()).unwrap();
    Ok(row)
}

async fn wait_copy(dir: &Path, released: u64) {
    tokio::time::timeout(LIMIT, async {
        loop {
            let row = control(dir, "deploy.test", &["inspect"]).await.unwrap();
            assert_eq!(row["playback"]["released"], released);
            if row["playback"]["waiting_type"].as_str() == Some("bin:deploy::NInc#v1") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

async fn wait_ledger(dir: &Path, expected: &str) {
    tokio::time::timeout(LIMIT, async {
        while fs::read_to_string(dir.join("ledger")).unwrap() != expected {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn controls_only_the_selected_source_revision() {
    if let Ok(args) = std::env::var("PARROT_PLAYBACK_TEST_ARGS") {
        let args: Vec<String> = serde_json::from_str(&args).unwrap();
        // Keep the CLI response on its own line after libtest prints the case name.
        println!();
        if let Err(e) = Box::pin(parrot_app::cli::execute(args.into_iter().map(Into::into))).await {
            eprintln!("{e}");
            std::process::exit(1);
        }
        return;
    }
    Box::pin(scenario(None)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires the pre-playback source node binary in PARROT_TEST_PRE_PLAYBACK_NODE"]
async fn pre_playback_source_keeps_serving_primary_and_shadow() {
    let binary = std::env::var_os("PARROT_TEST_PRE_PLAYBACK_NODE").expect("old source executable");
    Box::pin(scenario(Some(Path::new(&binary)))).await;
}

async fn scenario(old_binary: Option<&Path>) {
    let temp = Temp::new();
    let dir = &temp.0;
    let issue = issue_credentials(&temp);
    for name in [TARGET, SOURCE, "ordinary.test"] {
        issue(name);
    }
    let deploy_tls = issue("deploy.test");
    let client = RemoteActorSystem::new(
        RemoteConfig::tcp("operator.test", None).with_mtls(issue("operator.test"), []),
        Arc::new(Empty),
    )
    .unwrap();
    let external =
        if old_binary.is_none() && std::env::var_os("PARROT_NATIVE_PEER_EXCHANGE").is_some() {
            Some(external_peer(&temp, SOURCE).await)
        } else {
            None
        };
    let (target, target_addr) =
        start_ledger_with_seed(dir, &std::env::current_exe().unwrap(), external.as_ref()).await;
    let (source, source_addr) = match external {
        Some(addr) => (None, addr),
        None => {
            let (child, addr) = start_node_binary(
                &temp,
                SOURCE,
                "tcp",
                Some(&target_addr),
                "operator.test,deploy.test",
                old_binary.unwrap_or(Path::new(env!("CARGO_BIN_EXE_parrot-node"))),
            )
            .await;
            (Some(child), addr)
        }
    };
    client.start().await.unwrap();
    for addr in [&source_addr, &target_addr] {
        client.connect(addr).await.unwrap();
    }
    for identity in ["deploy.test", "ordinary.test"] {
        let d = dir.display();
        fs::write(
            dir.join(format!("{identity}.toml")),
            format!(
                r#"
[remote.node]
node_id="{identity}"
scheme="tcp"
bind="127.0.0.1:0"
seeds=["tcp://{SOURCE}@{}"]
[remote.security]
mode="mtls"
cert_path="{d}/{identity}.crt"
key_path="{d}/{identity}.key"
ca_path="{d}/ca.pem"
"#,
                source_addr.addr
            ),
        )
        .unwrap();
    }
    let manifest = ledger_manifest();
    let observed = deploy_and_observe(&client, &manifest, &[SOURCE, TARGET, TARGET]).await;
    let journal = dir.join("journal");
    fs::create_dir(&journal).unwrap();
    let mut owner = MirrorSupervisor::open(
        &journal,
        manifest.clone(),
        Arc::new(SystemClock),
        Default::default(),
    )
    .unwrap();
    reconcile(&mut owner, &observed, &client).await;
    let entry = &owner.responsibilities()[SOURCE];
    let policy = &entry.policies[0];
    let slot = entry.target_slots.as_ref().unwrap()[&policy.shadow_path];
    let target_scope = MirrorTarget {
        source: SOURCE.into(),
        source_session: entry.session,
        address: parrot_remote::mirror::parse_instance_shadow(&policy.shadow_path).unwrap(),
    };
    let scope = MirrorPlaybackScope {
        session: entry.session,
        revision: entry.revision,
        source_prefix: policy.source_prefix.clone(),
    };
    let write_scope = |s: &MirrorPlaybackScope| {
        fs::write(
            dir.join("source.json"),
            serde_json::to_vec(&json!({"node":SOURCE,"scope":s})).unwrap(),
        )
        .unwrap()
    };
    write_scope(&scope);
    if old_binary.is_some() {
        for command in [
            &["inspect"][..],
            &["pause"],
            &["step", "0"],
            &["slow", "500"],
            &["resume"],
        ] {
            let err = control(dir, "deploy.test", command).await.unwrap_err();
            assert!(
                err.contains("peer lacks negotiated source mirror playback"),
                "{command:?}: {err}"
            );
        }
        assert_eq!(increment(&client, SOURCE, "reader", 2).await, 2);
        wait_ledger(dir, "2\n").await;
        let mut removed = manifest;
        removed.mirrors.clear();
        owner.submit(removed).unwrap();
        reconcile(&mut owner, &observed, &client).await;
        assert!(owner.responsibilities().is_empty());
        assert_eq!(
            client
                .control_mirror(
                    TARGET,
                    MirrorControl::InspectTarget {
                        session: slot,
                        target: target_scope
                    }
                )
                .await
                .unwrap(),
            MirrorControlReply::Retired { session: slot }
        );
        assert_eq!(increment(&client, SOURCE, "reader", 3).await, 5);
        assert_eq!(fs::read_to_string(dir.join("ledger")).unwrap(), "2\n");
        eprintln!("old source refused five playback commands; primary total 5, shadow commits 2, target retired");
        finish(dir, &client, source, target).await;
        return;
    }
    let unauthorized = control(dir, "ordinary.test", &["pause"]).await.unwrap_err();
    assert!(
        unauthorized.contains("authorized") || unauthorized.contains("Forbidden"),
        "{unauthorized}"
    );
    write_scope(&MirrorPlaybackScope {
        revision: scope.revision + 1,
        ..scope.clone()
    });
    assert!(control(dir, "deploy.test", &["pause"])
        .await
        .unwrap_err()
        .contains("revision"));
    write_scope(&MirrorPlaybackScope {
        source_prefix: format!("{}/child", scope.source_prefix),
        ..scope.clone()
    });
    assert!(control(dir, "deploy.test", &["pause"])
        .await
        .unwrap_err()
        .contains("exact source prefix"));
    write_scope(&scope);
    let ctl = |cmd| control(dir, "deploy.test", cmd);
    let paused = ctl(&["pause"]).await.unwrap();
    assert_eq!(paused["scope"], serde_json::to_value(&scope).unwrap());
    assert_eq!(paused["playback"]["paused"], true);
    assert_eq!(increment(&client, SOURCE, "reader", 2).await, 2);
    assert_eq!(increment(&client, SOURCE, "reader", 3).await, 5);
    wait_copy(dir, 0).await;
    assert_eq!(fs::read_to_string(dir.join("ledger")).unwrap(), "");
    response_loss::lose_step_reply(dir, &source_addr, &scope, deploy_tls).await;
    wait_ledger(dir, "2\n").await;
    wait_copy(dir, 1).await;
    assert!(ctl(&["step", "0"])
        .await
        .unwrap_err()
        .contains("release count has changed"));
    wait_copy(dir, 1).await;
    assert_eq!(fs::read_to_string(dir.join("ledger")).unwrap(), "2\n");
    let start = tokio::time::Instant::now();
    let slow = ctl(&["slow", "500"]).await.unwrap();
    assert_eq!(slow["playback"]["delay_ms"], 500);
    wait_ledger(dir, "2\n3\n").await;
    assert!(start.elapsed() >= Duration::from_millis(500));
    ctl(&["resume"]).await.unwrap();
    assert_eq!(increment(&client, SOURCE, "reader", 5).await, 10);
    wait_ledger(dir, "2\n3\n5\n").await;
    ctl(&["pause"]).await.unwrap();
    assert_eq!(increment(&client, SOURCE, "reader", 7).await, 17);
    wait_copy(dir, 3).await;
    let mut removed = manifest.clone();
    removed.mirrors.clear();
    owner.submit(removed).unwrap();
    reconcile(&mut owner, &observed, &client).await;
    assert!(owner.responsibilities().is_empty());
    assert_eq!(
        client
            .control_mirror(
                TARGET,
                MirrorControl::InspectTarget {
                    session: slot,
                    target: target_scope
                }
            )
            .await
            .unwrap(),
        MirrorControlReply::Retired { session: slot }
    );
    assert_eq!(increment(&client, SOURCE, "reader", 11).await, 28);
    assert_eq!(fs::read_to_string(dir.join("ledger")).unwrap(), "2\n3\n5\n");
    owner.submit(manifest).unwrap();
    reconcile(&mut owner, &observed, &client).await;
    assert_ne!(owner.responsibilities()[SOURCE].session, scope.session);
    assert!(ctl(&["resume"])
        .await
        .unwrap_err()
        .contains("no longer active"));
    assert_eq!(increment(&client, SOURCE, "reader", 13).await, 41);
    wait_ledger(dir, "2\n3\n5\n13\n").await;
    eprintln!("source totals 2,5,10,17,28,41; shadow commits 2,3,5,13; retired target slot {}; stale step and replaced session refused",slot.sequence);
    finish(dir, &client, source, target).await;
}

async fn finish(
    dir: &Path,
    client: &Arc<RemoteActorSystem>,
    mut source: Option<tokio::process::Child>,
    mut target: tokio::process::Child,
) {
    client.shutdown().await.unwrap();
    if let Some(child) = &mut source {
        stop_node(child, "playback source").await;
    }
    fs::write(dir.join("finish"), []).unwrap();
    assert!(tokio::time::timeout(LIMIT, target.wait())
        .await
        .unwrap()
        .unwrap()
        .success());
}
