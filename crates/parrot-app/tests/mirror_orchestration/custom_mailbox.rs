// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_api::address::MailboxId;

/// A fixed reference to a real worker. The host assigns its identity on
/// creation and exposes only messaging and mailbox identity to the runtime.
#[derive(Debug, Clone)]
pub(super) struct CustomMailbox {
    id: MailboxId,
    actor: Arc<dyn ActorRef>,
}

impl CustomMailbox {
    pub(super) fn new(actor: Arc<dyn ActorRef>) -> Self {
        Self {
            id: MailboxId::new_v4(),
            actor,
        }
    }
}

impl ActorRef for CustomMailbox {
    fn mailbox_id(&self) -> Option<MailboxId> {
        Some(self.id)
    }
    fn send(&self, msg: BoxedMessage) -> BoxedFuture<'_, ActorResult<BoxedMessage>> {
        self.actor.send(msg)
    }
    fn send_with_timeout(
        &self,
        msg: BoxedMessage,
        timeout: Option<Duration>,
    ) -> BoxedFuture<'_, ActorResult<BoxedMessage>> {
        self.actor.send_with_timeout(msg, timeout)
    }
    fn deliver(&self, msg: BoxedMessage) -> BoxedFuture<'_, ActorResult<()>> {
        self.actor.deliver(msg)
    }
    fn stop(&self) -> BoxedFuture<'_, ActorResult<()>> {
        self.actor.stop()
    }
    fn path(&self) -> String {
        self.actor.path()
    }
    fn is_alive(&self) -> BoxedFuture<'_, bool> {
        self.actor.is_alive()
    }
    fn clone_boxed(&self) -> Box<dyn ActorRef> {
        Box::new(self.clone())
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[derive(Default)]
struct Registry(std::sync::RwLock<std::collections::BTreeMap<String, Arc<dyn ActorRef>>>);

#[async_trait::async_trait]
impl LocalLookup for Registry {
    async fn lookup(&self, path: &str) -> Option<Box<dyn ActorRef>> {
        self.0.read().unwrap().get(path).map(|r| r.clone_boxed())
    }
}

#[tokio::test]
async fn custom_mailbox_assembly_binds_both_original_instances() {
    use parrot_remote::mirror::WireMirrorPolicy;
    let host = Host::new(true, true).await;
    let registry = Arc::new(Registry::default());
    let primary = "/user/primary";
    let shadow = "/user/shadow";
    for path in [primary, shadow] {
        let actor = CustomMailbox::new(host.engine.get_actor_ref(path).unwrap());
        assert!(actor.death_watch().is_none());
        registry
            .0
            .write()
            .unwrap()
            .insert(path.into(), Arc::new(actor));
    }
    let id = "custom-mailbox-assembly";
    let mut config = RemoteConfig::tcp(id, Some("127.0.0.1:0".parse().unwrap()));
    config.security = RemoteSecurity::InsecureDevelopment;
    let node = RemoteActorSystem::new(config, registry.clone()).unwrap();
    node.start().await.unwrap();
    host.client
        .connect(&NodeAddr::tcp(id, node.local_addr().unwrap()))
        .await
        .unwrap();
    let group = node
        .register_assembly_mirrors(
            vec![(WireMirrorPolicy::new(primary, shadow), Default::default())],
            &registry.0.read().unwrap(),
        )
        .unwrap();
    let handle = group.handle_for(primary).unwrap();
    let address = host
        .client
        .remote_ref(&format!("parrot://{id}{primary}"))
        .unwrap();
    let send = |value| {
        let address = &address;
        async move {
            let reply = address.send(Box::new(Work(value))).await.unwrap();
            assert_eq!(reply.downcast::<Work>().unwrap().0, value + 1);
        }
    };
    send(37).await;
    host.wait("shadow", 37).await;
    for (path, replacement, value) in [(shadow, "new-shadow", 41), (primary, "new-primary", 47)] {
        host.engine
            .get_actor_ref(path)
            .unwrap()
            .stop()
            .await
            .unwrap();
        host.engine
            .spawn_at(
                Observe {
                    name: replacement,
                    seen: host.seen.clone(),
                    hold: None,
                },
                path,
                None,
                Default::default(),
            )
            .await
            .unwrap();
        let new = CustomMailbox::new(host.engine.get_actor_ref(path).unwrap());
        registry
            .0
            .write()
            .unwrap()
            .insert(path.into(), Arc::new(new));
        send(value).await;
    }
    host.wait("new-primary", 47).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while handle.stats().failed == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let stats = handle.stats();
    assert_eq!((stats.enqueued, stats.delivered, stats.failed), (2, 1, 1));
    assert!(!host
        .seen
        .lock()
        .unwrap()
        .iter()
        .any(|(name, _, _)| *name == "new-shadow"));
    group.cancel();
    handle.wait_closed().await;
    node.shutdown().await.unwrap();
    host.close().await;
}
