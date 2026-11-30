// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_api::errors::ActorError;
use parrot_config::actor_acl::ActorAcl;

#[derive(serde::Serialize, serde::Deserialize, parrot_api_derive::RemoteMessage)]
struct Echo(u64);
impl parrot_api::Message for Echo {
    type Result = Echo;
}

fn forbidden<T>(result: ActorResult<T>) {
    assert!(
        matches!(result.err(), Some(ActorError::MessageHandlingError(detail)) if detail.starts_with("forbidden:"))
    );
}

#[derive(Clone, Debug)]
struct Recorder(&'static str, tokio::sync::mpsc::UnboundedSender<u64>);

impl ActorRef for Recorder {
    fn deliver<'a>(&'a self, msg: BoxedMessage) -> BoxedFuture<'a, ActorResult<()>> {
        Box::pin(async move {
            self.1.send(msg.downcast_ref::<Work>().unwrap().0).unwrap();
            Ok(())
        })
    }
    fn send<'a>(&'a self, msg: BoxedMessage) -> BoxedFuture<'a, ActorResult<BoxedMessage>> {
        Box::pin(async move {
            if let Some(echo) = msg.downcast_ref::<Echo>() {
                self.1.send(echo.0).unwrap();
                return Ok(msg);
            }
            self.deliver(msg).await?;
            Ok(Box::new(()) as BoxedMessage)
        })
    }
    fn send_with_timeout<'a>(
        &'a self,
        msg: BoxedMessage,
        _: Option<Duration>,
    ) -> BoxedFuture<'a, ActorResult<BoxedMessage>> {
        self.send(msg)
    }
    fn path(&self) -> String {
        self.0.into()
    }
    fn is_alive<'a>(&'a self) -> BoxedFuture<'a, bool> {
        Box::pin(async { true })
    }
    fn stop<'a>(&'a self) -> BoxedFuture<'a, ActorResult<()>> {
        Box::pin(async { Ok(()) })
    }
    fn clone_boxed(&self) -> BoxedActorRef {
        Box::new(self.clone())
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

struct Actors {
    first: Recorder,
    second: Recorder,
}
#[async_trait::async_trait]
impl LocalLookup for Actors {
    async fn lookup(&self, path: &str) -> Option<BoxedActorRef> {
        match path {
            "/first" => Some(Box::new(self.first.clone())),
            "/second" => Some(Box::new(self.second.clone())),
            _ => None,
        }
    }
}

#[tokio::test]
async fn direct_and_ordered_routed_calls_enforce_each_actor_source_grant() {
    let ca = pki::Pki::new().with_hub("hub.test");
    let config = |name| {
        RemoteConfig::tcp(name, Some("127.0.0.1:0".parse().unwrap())).with_mtls(ca.node(name), [])
    };
    let first = start(config("first.test"), Arc::new(Empty)).await;
    let second = start(config("second.test"), Arc::new(Empty)).await;
    let hub = start(
        config("hub.test").with_role(TopologyRole::Hub),
        Arc::new(Empty),
    )
    .await;
    let (one, mut received_one) = tokio::sync::mpsc::unbounded_channel();
    let (two, mut received_two) = tokio::sync::mpsc::unbounded_channel();
    let dir = tempfile::tempdir().unwrap();
    let tls = ca.node("server.test");
    for (name, pem) in [
        ("cert", tls.cert_pem),
        ("key", tls.key_pem),
        ("ca", tls.ca_pem),
    ] {
        std::fs::write(dir.path().join(name), pem).unwrap();
    }
    let file = dir.path().join("parrot.toml");
    let base = dir.path().display();
    std::fs::write(
        &file,
        format!(
            r#"
[remote.node]
node_id = "server.test"
bind = "127.0.0.1:0"
[remote.reorder]
ordered_relays = ["hub.test"]
[remote.security]
mode = "mtls"
cert_path = "{base}/cert"
key_path = "{base}/key"
ca_path = "{base}/ca"
[remote.security.actor_acl]
"/first" = ["first.test"]
"/second" = ["second.test"]
"#
        ),
    )
    .unwrap();
    let resolved = parrot_config::ParrotConfig::default()
        .load_file(file)
        .unwrap()
        .build()
        .unwrap();
    let policy = RemoteConfig::from_resolved_async(&resolved, Duration::from_secs(3))
        .await
        .unwrap();
    let target = start(
        policy,
        Arc::new(Actors {
            first: Recorder("/first", one),
            second: Recorder("/second", two),
        }),
    )
    .await;
    let addr = |name, sys: &RemoteActorSystem| NodeAddr::tcp(name, sys.local_addr().unwrap());
    for node in [&first, &second, &target] {
        node.connect(&addr("hub.test", &hub)).await.unwrap();
    }
    let via = first.remote_ref("parrot://server.test/first").unwrap();
    strict(&via, 1).await;
    seen(&mut received_one, 1).await;
    let other = first.remote_ref("parrot://server.test/second").unwrap();
    forbidden(other.resolve_ordered_endpoint(Duration::from_secs(3)).await);
    let other_via = second.remote_ref("parrot://server.test/second").unwrap();
    strict(&other_via, 8).await;
    seen(&mut received_two, 8).await;
    forbidden(
        other
            .deliver_ordered(Box::new(Work(9)), Default::default())
            .await,
    );
    let wait = Duration::from_secs(3);
    // Legacy forwarded application requests have no authenticated origin.
    forbidden(via.deliver_with_ack(Box::new(Work(2)), wait).await);
    for node in [&first, &second] {
        node.connect(&addr("server.test", &target)).await.unwrap();
    }
    let first_ref = first.remote_ref("parrot://server.test/first").unwrap();
    let second_ref = second.remote_ref("parrot://server.test/second").unwrap();
    let unauthorized = second.remote_ref("parrot://server.test/first").unwrap();
    forbidden(unauthorized.deliver_with_ack(Box::new(Work(3)), wait).await);
    forbidden(
        unauthorized
            .send_with_timeout(Box::new(Echo(4)), Some(wait))
            .await,
    );
    forbidden(unauthorized.deliver(Box::new(Work(5))).await);
    let answer = first_ref
        .send_with_timeout(Box::new(Echo(10)), Some(wait))
        .await
        .unwrap();
    assert_eq!(answer.downcast_ref::<Echo>().unwrap().0, 10);
    seen(&mut received_one, 10).await;
    let direct = second
        .links_snapshot()
        .await
        .into_iter()
        .find(|(id, _, _)| id == "server.test")
        .unwrap()
        .1;
    for (path, value) in [("/first", 11), ("/second", 12)] {
        let bytes = parrot_api::message::serde_remote_serialize(&Work(value)).unwrap();
        direct
            .send(Frame::tell(path, Work::TYPE_KEY, bytes.into()))
            .await
            .unwrap();
    }
    seen(&mut received_two, 12).await;
    second_ref
        .deliver_with_ack(Box::new(Work(6)), wait)
        .await
        .unwrap();
    seen(&mut received_two, 6).await;
    first_ref
        .deliver_with_ack(Box::new(Work(7)), wait)
        .await
        .unwrap();
    seen(&mut received_one, 7).await;
    for node in [&first, &second, &hub, &target] {
        node.shutdown().await.unwrap();
    }
    assert!(received_one.try_recv().is_err());
    assert!(received_two.try_recv().is_err());
}

struct Alias;
#[async_trait::async_trait]
impl LocalLookup for Alias {
    async fn lookup(&self, _: &str) -> Option<BoxedActorRef> {
        None
    }
    fn forwarding_target(&self, path: &str) -> Option<String> {
        matches!(path, "/open" | "/closed").then(|| "parrot://end.test/target".into())
    }
}

#[tokio::test]
async fn ordered_alias_and_terminal_each_require_a_grant() {
    let pki = Pki::new();
    let config = |name| {
        RemoteConfig::tcp(name, Some("127.0.0.1:0".parse().unwrap())).with_mtls(pki.node(name), [])
    };
    let first = start(config("first.test"), Arc::new(Empty)).await;
    let second = start(config("second.test"), Arc::new(Empty)).await;
    let mut gateway = config("alias.test");
    gateway.actor_acl = Some(ActorAcl(
        [(
            "/open".into(),
            ["first.test".into(), "second.test".into()].into(),
        )]
        .into(),
    ));
    let host = start(gateway, Arc::new(Alias)).await;
    let mut policy = config("end.test").with_ordered_relays(["alias.test".into()]);
    policy.actor_acl = Some(ActorAcl(
        [("/target".into(), ["first.test".into()].into())].into(),
    ));
    let (actor, mut received) = state();
    let target = start(policy, Arc::new(Target(actor))).await;
    for node in [&first, &second] {
        node.connect(&NodeAddr::tcp("alias.test", host.local_addr().unwrap()))
            .await
            .unwrap();
    }
    host.connect(&NodeAddr::tcp("end.test", target.local_addr().unwrap()))
        .await
        .unwrap();
    let wait = Duration::from_secs(3);
    for (node, path) in [(&first, "/closed"), (&second, "/open")] {
        let reference = node
            .remote_ref(&format!("parrot://alias.test{path}"))
            .unwrap();
        forbidden(reference.resolve_ordered_endpoint(wait).await);
        forbidden(
            reference
                .deliver_ordered(Box::new(Work(2)), Default::default())
                .await,
        );
    }
    strict(&first.remote_ref("parrot://alias.test/open").unwrap(), 1).await;
    seen(&mut received, 1).await;
    for node in [&first, &second, &host, &target] {
        node.shutdown().await.unwrap();
    }
    assert!(received.try_recv().is_err());
}
