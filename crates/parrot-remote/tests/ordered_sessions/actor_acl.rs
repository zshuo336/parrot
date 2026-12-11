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
pub(super) struct Recorder(
    pub(super) &'static str,
    pub(super) tokio::sync::mpsc::UnboundedSender<u64>,
);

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
actor_relays = ["hub.test"]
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
    via.deliver_with_ack(Box::new(Work(2)), wait).await.unwrap();
    seen(&mut received_one, 2).await;
    let reply = other_via
        .send_with_timeout(Box::new(Echo(13)), Some(wait))
        .await
        .unwrap();
    assert_eq!(reply.downcast_ref::<Echo>().unwrap().0, 13);
    seen(&mut received_two, 13).await;
    forbidden(other.deliver_with_ack(Box::new(Work(14)), wait).await);
    forbidden(
        other
            .send_with_timeout(Box::new(Echo(15)), Some(wait))
            .await,
    );
    let first_hop = first.links_snapshot().await;
    assert_eq!(first_hop.len(), 1);
    assert_eq!(first_hop[0].0, "hub.test");
    for (actor, value) in [("second", 16), ("first", 17)] {
        let data = parrot_api::message::serde_remote_serialize(&Work(value)).unwrap();
        first_hop[0]
            .1
            .send(Frame::tell(
                &format!("parrot://server.test/{actor}"),
                Work::TYPE_KEY,
                data.into(),
            ))
            .await
            .unwrap();
    }
    seen(&mut received_one, 17).await;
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

struct ForwardTo(&'static str);

/// Use an actual packaged node from before the origin extension during rolling-upgrade validation.
#[tokio::test]
#[ignore = "requires PARROT_LEGACY_NODE pointing to a pre-actor-origin parrot-node"]
async fn pre_extension_hub_preserves_legacy_traffic_and_cannot_attest_a_source() {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let executable = std::env::var_os("PARROT_LEGACY_NODE").expect("set PARROT_LEGACY_NODE");
    let dir = tempfile::tempdir().unwrap();
    let pki = Pki::new().with_hub("legacy.test");
    let tls = pki.node("legacy.test");
    for (file, bytes) in [
        ("ca", tls.ca_pem),
        ("key", tls.key_pem),
        ("cert", tls.cert_pem),
    ] {
        std::fs::write(dir.path().join(file), bytes).unwrap();
    }
    std::fs::write(
        dir.path().join("node.toml"),
        r#"[remote.node]
node_id = "legacy.test"
topology_role = "hub"
bind = "127.0.0.1:0"
[remote.security]
mode = "mtls"
ca_path = "ca"
cert_path = "cert"
key_path = "key"
"#,
    )
    .unwrap();
    let mut cmd = tokio::process::Command::new(executable);
    for (k, _) in std::env::vars_os().filter(|(k, _)| k.to_string_lossy().starts_with("PARROT_")) {
        cmd.env_remove(k);
    }
    let mut child = cmd
        .current_dir(dir.path())
        .env("PARROT_CONFIG", "node.toml")
        .env("PARROT_ACTORS", "")
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let address = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let line = lines
                .next_line()
                .await
                .unwrap()
                .expect("legacy hub exited before readiness");
            if let Some(addr) = line.strip_prefix("PARROT_NODE_READY=") {
                break addr.parse().unwrap();
            }
        }
    })
    .await
    .unwrap();
    let config = |name| {
        RemoteConfig::tcp(name, Some("127.0.0.1:0".parse().unwrap())).with_mtls(pki.node(name), [])
    };
    let source = start(config("writer.test"), Arc::new(Empty)).await;
    let endpoint = NodeAddr::tcp("legacy.test", address);
    source.connect(&endpoint).await.unwrap();
    for closed in [false, true] {
        let name = if closed {
            "restricted.test"
        } else {
            "open.test"
        };
        let mut cfg = config(name);
        cfg.actor_relays.insert("legacy.test".into());
        if closed {
            cfg.actor_acl = Some(ActorAcl(
                [("/first".into(), ["writer.test".into()].into())].into(),
            ));
        }
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let target = start(
            cfg,
            Arc::new(Actors {
                first: Recorder("/first", tx.clone()),
                second: Recorder("/second", tx),
            }),
        )
        .await;
        target.connect(&endpoint).await.unwrap();
        let reference = source
            .remote_ref(&format!("parrot://{name}/first"))
            .unwrap();
        let wait = Duration::from_secs(3);
        let res = reference.deliver_with_ack(Box::new(Work(24)), wait).await;
        if closed {
            forbidden(res);
            source
                .connect(&NodeAddr::tcp(name, target.local_addr().unwrap()))
                .await
                .unwrap();
            reference
                .deliver_with_ack(Box::new(Work(25)), wait)
                .await
                .unwrap();
            seen(&mut rx, 25).await;
        } else {
            res.unwrap();
            seen(&mut rx, 24).await;
        }
        target.shutdown().await.unwrap();
    }
    source.shutdown().await.unwrap();
    child.kill().await.unwrap();
    child.wait().await.unwrap();
}
#[async_trait::async_trait]
impl LocalLookup for ForwardTo {
    async fn lookup(&self, _: &str) -> Option<BoxedActorRef> {
        None
    }
    fn forwarding_target(&self, path: &str) -> Option<String> {
        (path == "/alias").then(|| self.0.into())
    }
}

#[tokio::test]
async fn ordinary_aliases_preserve_sources_only_over_a_continuous_trusted_chain() {
    for (scheme, trust_middle, trust_target) in [
        ("tcp", true, true),
        ("quic", true, true),
        ("tcp", false, true),
        ("tcp", true, false),
    ] {
        let ca = Pki::new();
        let bind = Some("127.0.0.1:0".parse().unwrap());
        let config = |id| {
            if scheme == "tcp" {
                RemoteConfig::tcp(id, bind)
            } else {
                RemoteConfig::quic(id, bind)
            }
            .with_mtls(ca.node(id), [])
        };
        let endpoint = |id, node: &RemoteActorSystem| {
            if scheme == "tcp" {
                NodeAddr::tcp(id, node.local_addr().unwrap())
            } else {
                NodeAddr::quic(id, node.local_addr().unwrap())
            }
        };
        let writer = start(config("writer.test"), Arc::new(Empty)).await;
        let other = start(config("other.test"), Arc::new(Empty)).await;
        let first = start(
            config("first.test"),
            Arc::new(ForwardTo("parrot://middle.test/alias")),
        )
        .await;
        let mut mid = config("middle.test");
        if trust_middle {
            mid.actor_relays.insert("first.test".into());
        }
        let middle = start(mid, Arc::new(ForwardTo("parrot://target.test/first"))).await;
        let mut policy = config("target.test");
        if trust_target {
            policy.actor_relays.insert("middle.test".into());
        }
        policy.actor_acl = Some(ActorAcl(
            [("/first".into(), ["writer.test".into()].into())].into(),
        ));
        let (inbox, mut received) = tokio::sync::mpsc::unbounded_channel();
        let target = start(
            policy,
            Arc::new(Actors {
                first: Recorder("/first", inbox.clone()),
                second: Recorder("/second", inbox),
            }),
        )
        .await;
        // Both TCP/QUIC HELLO and ACK carry a directional opt-in.
        for client in [&writer, &other] {
            client
                .connect(&endpoint("first.test", &first))
                .await
                .unwrap();
        }
        middle
            .connect(&endpoint("first.test", &first))
            .await
            .unwrap();
        middle
            .connect(&endpoint("target.test", &target))
            .await
            .unwrap();
        let wait = Duration::from_secs(3);
        let path = "parrot://first.test/alias";
        let reference = writer.remote_ref(path).unwrap();
        forbidden(
            other
                .remote_ref(path)
                .unwrap()
                .deliver_with_ack(Box::new(Work(99)), wait)
                .await,
        );
        let answer = reference
            .send_with_timeout(Box::new(Echo(1)), Some(wait))
            .await;
        if trust_middle && trust_target {
            assert_eq!(answer.unwrap().downcast_ref::<Echo>().unwrap().0, 1);
            seen(&mut received, 1).await;
            reference
                .deliver_with_ack(Box::new(Work(2)), wait)
                .await
                .unwrap();
            seen(&mut received, 2).await;
            let links = writer.links_snapshot().await;
            let bytes = parrot_api::message::serde_remote_serialize(&Work(3)).unwrap();
            links[0]
                .1
                .send(Frame::tell_with_seq(path, Work::TYPE_KEY, bytes.into(), 1))
                .await
                .unwrap();
            seen(&mut received, 3).await;
        } else {
            forbidden(answer);
            forbidden(reference.deliver_with_ack(Box::new(Work(2)), wait).await);
        }
        for node in [&writer, &other, &first, &middle, &target] {
            node.shutdown().await.unwrap();
        }
        assert!(received.try_recv().is_err());
    }
}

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
