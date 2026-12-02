// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot::thread::config::ThreadActorSystemConfig;
use parrot_remote::LocalLookup;
use std::sync::{mpsc, Mutex};

#[cfg(unix)]
#[path = "retirement_cli.rs"]
mod cli;

struct PausedShadow {
    lookup: ApplicationLookup,
    entered: tokio::sync::Notify,
    release: Mutex<Option<mpsc::Receiver<()>>>,
}

#[async_trait::async_trait]
impl LocalLookup for PausedShadow {
    async fn lookup(&self, path: &str) -> Option<BoxedActorRef> {
        let target = self.lookup.lookup(path).await;
        if path == "/user/shadow" {
            let pause = self.release.lock().unwrap().take();
            if let Some(release) = pause {
                self.entered.notify_one();
                // A synchronous application callback cannot be interrupted mid-poll.
                let _ = release.recv_timeout(Duration::from_secs(15));
            }
        }
        target
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn disconnected_client_and_stalled_shadow_preserve_components_until_retry() {
    let mut app = manifest();
    app.config_overlay = Some(toml::from_str("[thread]\nshutdown_timeout_ms = 200").unwrap());
    let resolved = parrot_app::assemble::effective_config(&app, &Default::default()).unwrap();
    let engine = ThreadActorSystem::shared(ThreadActorSystemConfig::from_resolved(&resolved));
    let (release, resume) = mpsc::channel();
    let lookup = Arc::new(PausedShadow {
        lookup: ApplicationLookup {
            ts: engine.clone(),
            routes: Arc::new(GatewayRoutes::default()),
        },
        entered: Default::default(),
        release: Mutex::new(Some(resume)),
    });
    let remote = RemoteActorSystem::new(
        RemoteConfig::tcp("mirror-retire", Some("127.0.0.1:0".parse().unwrap())),
        lookup.clone(),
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
        .connect(&NodeAddr::tcp(
            "mirror-retire",
            remote.local_addr().unwrap(),
        ))
        .await
        .unwrap();
    let primary = peer
        .remote
        .remote_ref("parrot://mirror-retire/user/primary")
        .unwrap();
    assert_eq!(
        primary
            .send(Box::new(Work(40)))
            .await
            .unwrap()
            .downcast::<Work>()
            .unwrap()
            .0,
        41
    );
    tokio::time::timeout(Duration::from_secs(4), lookup.entered.notified())
        .await
        .unwrap();
    peer.close().await;
    let error = context.teardown(&deployer).await.unwrap_err();
    assert!(
        error.to_string().contains("mirror retirement timed out"),
        "{error}"
    );
    assert_eq!(
        context.started().len(),
        2,
        "mirror callback was still running when components were retired"
    );
    for path in ["/user/primary", "/user/shadow"] {
        assert!(engine.get_actor_ref(path).unwrap().is_alive().await);
    }
    assert!(context
        .component_ref("primary")
        .unwrap()
        .send(Box::new(Work(41)))
        .await
        .is_err());
    release.send(()).unwrap();
    context.drain(&deployer).await.unwrap();
    for (path, expected) in [("/user/primary", vec![40]), ("/user/shadow", vec![])] {
        let reply = engine
            .get_actor_ref(path)
            .unwrap()
            .send(Box::new(()))
            .await
            .unwrap();
        let seen = reply.downcast::<Vec<Seen>>().unwrap();
        assert_eq!(
            seen.iter().map(|event| event.value).collect::<Vec<_>>(),
            expected,
            "{path}"
        );
    }
    context.teardown(&deployer).await.unwrap();
    assert!(context.started().is_empty());
    assert!(engine.get_actor_ref("/user/shadow").is_none());
    assert!(engine.get_actor_ref("/user/primary").is_none());
    remote.shutdown().await.unwrap();
    engine.shutdown_internal().await.unwrap();
}
