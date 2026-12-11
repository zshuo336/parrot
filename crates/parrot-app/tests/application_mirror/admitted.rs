// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot::thread::config::ThreadActorSystemConfig;
use std::{io::Write, path::PathBuf};

struct Ledger(PathBuf);
impl Actor for Ledger {
    type Config = EmptyConfig;
    type Context = ThreadContext<Self>;
    fn receive_message<'a>(
        &'a mut self,
        msg: BoxedMessage,
        _: &'a mut Self::Context,
    ) -> BoxedFuture<'a, ActorResult<BoxedMessage>> {
        Box::pin(async move {
            if let Some(hook) = msg.downcast_ref::<parrot_app::assemble::ParrotAppHook>() {
                let entries = std::fs::read(self.0.join("ledger")).unwrap();
                assert_eq!(
                    entries,
                    [37, 41],
                    "business must finish before cleanup hooks"
                );
                let mut hooks = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(self.0.join("hooks"))
                    .unwrap();
                hooks.write_all(&[hook.0]).unwrap();
                return Ok(Box::new(*hook) as BoxedMessage);
            }
            let value = msg.downcast::<Work>().unwrap().0;
            if value == 37 {
                std::fs::write(self.0.join("entered"), []).unwrap();
                tokio::time::timeout(Duration::from_secs(8), async {
                    while !self.0.join("release").exists() {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                })
                .await
                .unwrap();
            }
            let mut journal = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.0.join("ledger"))
                .unwrap();
            journal.write_all(&[u8::try_from(value).unwrap()]).unwrap();
            Ok(Box::new(Work(value)) as BoxedMessage)
        })
    }
    fn state(&self) -> ActorState {
        ActorState::Running
    }
}

fn spawn_ledger(
    engine: Arc<ThreadActorSystem>,
    path: String,
    config: Option<toml::Table>,
) -> BoxedFuture<'static, ActorResult<BoxedActorRef>> {
    Box::pin(async move {
        let dir = PathBuf::from(config.unwrap()["directory"].as_str().unwrap());
        let actor = engine
            .spawn_at(Ledger(dir), &path, None, Default::default())
            .await
            .map_err(|error| parrot_api::errors::ActorError::InternalError(error.to_string()))?;
        Ok(Box::new(actor) as BoxedActorRef)
    })
}
parrot_api::message::inventory::submit! { ThreadPropsFactory { name: "app.mirror-ledger", spawn: spawn_ledger } }

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn disconnected_sender_preserves_active_and_queued_mirror_writes_across_teardown_timeout() {
    admitted_writes(false, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mirror_mailbox_wait_leaves_lifecycle_hooks_admissible() {
    admitted_writes(true, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sealed_mirror_mailbox_still_reports_earlier_writes() {
    admitted_writes(false, true).await;
}

async fn admitted_writes(with_hooks: bool, seal_mailbox: bool) {
    let disk = tempfile::tempdir().unwrap();
    let mut app = manifest();
    let shadow = &mut app.components[1];
    if with_hooks {
        shadow.hooks.on_drain = Some("/user/shadow".into());
        shadow.hooks.on_stop = Some("/user/shadow".into());
    }
    shadow.artifact = parrot_app::ArtifactRef::Props {
        factory: "app.mirror-ledger".into(),
    };
    shadow.config = Some(toml::Table::from_iter([(
        "directory".into(),
        disk.path().to_str().unwrap().into(),
    )]));
    app.config_overlay = Some(toml::from_str("[thread]\nshutdown_timeout_ms = 200").unwrap());
    let resolved = parrot_app::assemble::effective_config(&app, &Default::default()).unwrap();
    let engine = ThreadActorSystem::shared(ThreadActorSystemConfig::from_resolved(&resolved));
    let remote = RemoteActorSystem::new(
        RemoteConfig::tcp("ledger-host", Some("127.0.0.1:0".parse().unwrap())),
        Arc::new(ApplicationLookup {
            ts: engine.clone(),
            routes: Arc::new(GatewayRoutes::default()),
        }),
    )
    .unwrap();
    remote.start().await.unwrap();
    let spawner = ThreadPropsSpawner::with_remote(engine.clone(), remote.clone());
    let deployer = LocalDeployer {
        topology: &LocalTopology,
        gateway_factory: &NoGateway,
        parrot_spawner: &spawner,
    };
    let mut context = AssemblingContext::new().with_mirror_host(&remote);
    context
        .assemble(
            &plan(&app, &LocalTopology).unwrap(),
            &deployer,
            &app,
            &Default::default(),
        )
        .await
        .unwrap();
    let peer = Host::new();
    peer.remote.start().await.unwrap();
    peer.remote
        .connect(&NodeAddr::tcp("ledger-host", remote.local_addr().unwrap()))
        .await
        .unwrap();
    let primary = peer
        .remote
        .remote_ref("parrot://ledger-host/user/primary")
        .unwrap();
    for n in [37, 41] {
        assert_eq!(
            primary
                .send(Box::new(Work(n)))
                .await
                .unwrap()
                .downcast::<Work>()
                .unwrap()
                .0,
            n + 1
        );
    }
    tokio::time::timeout(Duration::from_secs(3), async {
        while !disk.path().join("entered").exists()
            || context.mirror_stats("/user/primary").unwrap().delivered != 2
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    peer.close().await;
    if seal_mailbox {
        assert!(
            engine
                .get_mailbox("/user/shadow")
                .unwrap()
                .seal_business()
                .await
        );
    }
    let first = context.teardown(&deployer).await;
    let still_owned = context.started().len();
    std::fs::write(disk.path().join("release"), []).unwrap();
    assert!(first.is_err() && still_owned == 2, "retired components with accepted mirror work outstanding: result={first:?}, owned={still_owned}");
    context.teardown(&deployer).await.unwrap();
    assert_eq!(std::fs::read(disk.path().join("ledger")).unwrap(), [37, 41]);
    use parrot_app::assemble::hook_phase::{DRAIN, STOP};
    if with_hooks {
        assert_eq!(
            std::fs::read(disk.path().join("hooks")).unwrap(),
            [DRAIN, STOP]
        );
    }
    assert!(context.started().is_empty());
    remote.shutdown().await.unwrap();
    engine.shutdown_internal().await.unwrap();
}

#[tokio::test]
async fn teardown_keeps_independently_replaced_shadow_alive() {
    let mut host = Host::new();
    host.assemble(&manifest()).await.unwrap();
    host.context
        .component_ref("primary")
        .unwrap()
        .send(Box::new(Work(9)))
        .await
        .unwrap();
    host.expect_count("/user/shadow", 1).await;
    host.context
        .component_ref("shadow")
        .unwrap()
        .stop()
        .await
        .unwrap();
    let replacement = spawn(host.engine.clone(), "/user/shadow".into(), None)
        .await
        .unwrap();
    let primary = host.context.component_ref("primary").unwrap();
    let reply = primary.send(Box::new(Work(47))).await.unwrap();
    assert_eq!(reply.downcast::<Work>().unwrap().0, 48);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let stats = host.context.mirror_stats("/user/primary").unwrap();
            if stats.delivered + stats.failed + stats.timed_out + stats.cancelled == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
    host.teardown().await;
    let after: Vec<_> = host
        .seen("/user/shadow")
        .await
        .into_iter()
        .map(|m| m.value)
        .collect();
    assert!(
        after.is_empty(),
        "retired assembly target was replaced but its mirror delivered {after:?}"
    );
    assert_eq!(
        replacement
            .send(Box::new(Work(10)))
            .await
            .unwrap()
            .downcast::<Work>()
            .unwrap()
            .0,
        11
    );
    host.close().await;
}
