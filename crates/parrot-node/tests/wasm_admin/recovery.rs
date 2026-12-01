// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot::thread::system::ThreadActorSystem;
use parrot_api::{
    errors::ActorError,
    types::{ActorResult, BoxedFuture},
};
use parrot_node::{runtime::RunningNode, CounterActor, NGetTotal, NInc, NTotal};
use std::{
    ffi::OsString,
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
};
use tokio::sync::Notify;

static ENTERED: Notify = Notify::const_new();
static RELEASE: Notify = Notify::const_new();
static STARTS: AtomicUsize = AtomicUsize::new(0);

fn gated(
    engine: Arc<ThreadActorSystem>,
    path: String,
    _: Option<toml::Table>,
) -> BoxedFuture<'static, ActorResult<BoxedActorRef>> {
    Box::pin(async move {
        let timeout_case = path.ends_with("/late-candidate");
        let actor = engine
            .spawn_at(CounterActor::default(), &path, None, Default::default())
            .await
            .map_err(|e| ActorError::InitializationError(e.to_string()))?;
        if STARTS.fetch_add(1, Ordering::SeqCst) == 0 || timeout_case {
            ENTERED.notify_one();
            RELEASE.notified().await;
        }
        Ok(Box::new(actor) as BoxedActorRef)
    })
}
parrot_api::message::inventory::submit! {
    parrot_app::host::ThreadPropsFactory { name: "contract.gated-candidate", spawn: gated }
}

async fn run(args: &[OsString]) -> Result<(), String> {
    if let Some(program) = std::env::var_os("PARROT_TEST_APP_BINARY") {
        let output = tokio::process::Command::new(program)
            .args(args)
            .output()
            .await
            .unwrap();
        return if output.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&output.stderr).into_owned())
        };
    }
    parrot_app::cli::execute(args.to_vec())
        .await
        .map_err(|e| e.to_string())
}

pub(super) async fn exercise(original: &[OsString; 7], dir: &Path, node: &RunningNode) {
    let manifest = dir.join("recovery.toml");
    let spec = r#"name = "recovery"
version = "2.0.0"
[[components]]
name = "recovering"
engine = "parrot"
placement = { role = "primary" }
artifact = { Props = { factory = "contract.gated-candidate" } }
[[components]]
name = "recovery-tail"
engine = "parrot"
deps = ["recovering"]
placement = { role = "primary" }
artifact = { Props = { factory = "deploy.echo" } }
"#;
    std::fs::write(&manifest, spec).unwrap();
    let journal = dir.join("stage-journal");
    std::fs::create_dir(&journal).unwrap();
    let mut args = original.to_vec();
    args[0] = "stage".into();
    args[6] = manifest.clone().into_os_string();
    args.extend(["--journal".into(), journal.clone().into_os_string()]);
    let mut process = None;
    let mut task = None;
    if let Some(program) = std::env::var_os("PARROT_TEST_APP_BINARY") {
        process = Some(
            tokio::process::Command::new(program)
                .args(&args)
                .kill_on_drop(true)
                .spawn()
                .unwrap(),
        );
    } else {
        let args = args.clone();
        task = Some(tokio::spawn(async move { run(&args).await }));
    }
    tokio::time::timeout(Duration::from_secs(20), ENTERED.notified())
        .await
        .unwrap();
    assert!(run(&args).await.unwrap_err().contains("journal lock"));
    let actor = node.thread.get_actor_ref("/user/recovering").unwrap();
    actor.send(Box::new(NInc(37))).await.unwrap();
    if let Some(mut child) = process {
        child.kill().await.unwrap();
        assert!(!child.wait().await.unwrap().success());
    }
    if let Some(task) = task {
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
    }
    RELEASE.notify_one();
    run(&args).await.unwrap();
    let value = || async {
        node.thread
            .get_actor_ref("/user/recovering")
            .unwrap()
            .send(Box::new(NGetTotal))
            .await
            .unwrap()
            .downcast::<NTotal>()
            .unwrap()
            .0
    };
    assert_eq!(value().await, 37);
    run(&args).await.unwrap();
    let mut foreign = args.clone();
    let other = dir.join("foreign-journal");
    std::fs::create_dir(&other).unwrap();
    foreign[8] = other.into_os_string();
    assert!(run(&foreign).await.unwrap_err().contains("already owned"));
    std::fs::write(&manifest, spec.replace("2.0.0", "3.0.0")).unwrap();
    assert!(run(&args)
        .await
        .unwrap_err()
        .contains("different deployment plan"));
    std::fs::write(&manifest, spec).unwrap();
    let mut retire = args[..7].to_vec();
    retire[0] = "retire".into();
    let mut pinned = args.clone();
    pinned[0] = "retire".into();
    let mut invalid = pinned.clone();
    invalid[8] = foreign[8].clone();
    assert!(run(&invalid)
        .await
        .unwrap_err()
        .contains("not been confirmed"));
    let missing = dir.join("empty-journal");
    std::fs::create_dir(&missing).unwrap();
    invalid[8] = missing.clone().into_os_string();
    assert!(run(&invalid)
        .await
        .unwrap_err()
        .contains("missing candidate journal"));
    assert!(!missing.join("stage.json").exists());
    let mut tail_only = parrot_app::AppManifest::from_toml(spec).unwrap();
    tail_only.components.remove(0);
    tail_only.components[0].deps.clear();
    std::fs::write(&manifest, tail_only.to_toml().unwrap()).unwrap();
    assert!(run(&pinned)
        .await
        .unwrap_err()
        .contains("different deployment plan"));
    run(&retire).await.unwrap();
    std::fs::write(&manifest, spec).unwrap();
    assert!(run(&args).await.unwrap_err().contains("recovery-tail"));
    assert_eq!(value().await, 37);
    assert!(node.thread.get_actor_ref("/user/recovery-tail").is_none());
    run(&pinned).await.unwrap();
    run(&pinned).await.unwrap();
    assert!(run(&args).await.unwrap_err().contains("recovering"));
    assert!(node.thread.get_actor_ref("/user/recovering").is_none());
    assert_eq!(STARTS.load(Ordering::SeqCst), 1);
    check_replaced_dependency(&args, &manifest, dir, node, spec).await;
    // Withhold the receipt through the real admin deadline, while ordinary
    // membership and service-route updates keep crossing this connection.
    let mut late = parrot_app::AppManifest::from_toml(spec).unwrap();
    let (first, second) = late.components.split_at_mut(1);
    first[0].name = "ready-dependency".into();
    second[0].name = "late-candidate".into();
    second[0].deps = vec![first[0].name.clone()];
    std::mem::swap(&mut first[0].artifact, &mut second[0].artifact);
    std::fs::write(&manifest, late.to_toml().unwrap()).unwrap();
    let late_journal = dir.join("late-journal");
    std::fs::create_dir(&late_journal).unwrap();
    args[8] = late_journal.into_os_string();
    let pending_args = args.clone();
    let started = std::time::Instant::now();
    let pending = tokio::spawn(async move { run(&pending_args).await });
    tokio::time::timeout(Duration::from_secs(20), ENTERED.notified())
        .await
        .unwrap();
    let dependency = node.thread.get_actor_ref("/user/ready-dependency").unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(50), pending)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(
        outcome.contains("admin timeout 30s") && outcome.contains("creation outcome unknown"),
        "{outcome}"
    );
    assert!(started.elapsed() >= Duration::from_secs(30));
    eprintln!(
        "unconfirmed creation after {:?}: {outcome}",
        started.elapsed()
    );
    let current = node.thread.get_actor_ref("/user/ready-dependency").unwrap();
    assert!(Arc::ptr_eq(&dependency, &current));
    RELEASE.notify_one();
    run(&args).await.unwrap();
    assert!(Arc::ptr_eq(
        &dependency,
        &node.thread.get_actor_ref("/user/ready-dependency").unwrap()
    ));
    assert_eq!(STARTS.load(Ordering::SeqCst), 2);
    run(&retire).await.unwrap();
}

async fn check_replaced_dependency(
    stage: &[OsString],
    manifest: &Path,
    dir: &Path,
    node: &RunningNode,
    spec: &str,
) {
    let spec = spec
        .replace("contract.gated-candidate", "deploy.counter")
        .replace("deploy.echo", "deploy.counter");
    std::fs::write(manifest, &spec).unwrap();
    let journal = dir.join("retirement-journal");
    std::fs::create_dir(&journal).unwrap();
    let mut stage = stage.to_vec();
    stage[8] = journal.clone().into_os_string();
    run(&stage).await.unwrap();
    let mut pinned = stage.clone();
    pinned[0] = "retire".into();
    let receipt = std::fs::read(journal.join("stage.json")).unwrap();
    let mut incomplete: serde_json::Value = serde_json::from_slice(&receipt).unwrap();
    incomplete["generations"]
        .as_object_mut()
        .unwrap()
        .remove("recovering")
        .unwrap();
    let invalid = dir.join("incomplete-journal");
    std::fs::create_dir(&invalid).unwrap();
    std::fs::write(
        invalid.join("stage.json"),
        serde_json::to_vec(&incomplete).unwrap(),
    )
    .unwrap();
    let mut invalid_args = pinned.clone();
    invalid_args[8] = invalid.into_os_string();
    assert!(run(&invalid_args)
        .await
        .unwrap_err()
        .contains("component set differs"));

    let bump = |name: &'static str, amount| async move {
        node.thread
            .get_actor_ref(name)
            .unwrap()
            .send(Box::new(NInc(amount)))
            .await
            .unwrap()
            .downcast::<NTotal>()
            .unwrap()
            .0
    };
    assert_eq!(bump("/user/recovery-tail", 19).await, 19);
    let mut dependency = parrot_app::AppManifest::from_toml(&spec).unwrap();
    dependency.components.truncate(1);
    std::fs::write(manifest, dependency.to_toml().unwrap()).unwrap();
    let retire = &pinned[..7];
    run(retire).await.unwrap();
    run(&stage[..7]).await.unwrap();
    assert_eq!(bump("/user/recovering", 23).await, 23);
    std::fs::write(manifest, &spec).unwrap();
    let error = run(&pinned).await.unwrap_err();
    assert!(
        error.contains("recovering") && error.contains("changed generation"),
        "{error}"
    );
    assert_eq!(bump("/user/recovering", 3).await, 26);
    assert_eq!(bump("/user/recovery-tail", 5).await, 24);
    assert_eq!(std::fs::read(journal.join("stage.json")).unwrap(), receipt);
    run(retire).await.unwrap();
}
