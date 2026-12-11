//! Actual physical-link retirement, routing and handshake metadata ownership.
use super::*;
use crate::{handshake::TopologyRole, topology::TopologyMode};
use futures::FutureExt;
use parrot_api::{
    address::ActorRef,
    types::{ActorResult, BoxedActorRef, BoxedFuture, BoxedMessage},
};
use std::{panic::AssertUnwindSafe, sync::Mutex};

struct Empty;
#[async_trait::async_trait]
impl LocalLookup for Empty {
    async fn lookup(&self, _: &str) -> Option<BoxedActorRef> {
        None
    }
}

#[derive(Clone, Debug, Default)]
struct Echo(Arc<Mutex<Vec<u64>>>);
impl Echo {
    fn record(&self, message: &BoxedMessage) {
        self.0
            .lock()
            .unwrap()
            .push(message.downcast_ref::<crate::ingress::TestAsk>().unwrap().0);
    }
}
impl ActorRef for Echo {
    fn send<'a>(&'a self, message: BoxedMessage) -> BoxedFuture<'a, ActorResult<BoxedMessage>> {
        Box::pin(async move {
            self.record(&message);
            Ok(message)
        })
    }
    fn send_with_timeout<'a>(
        &'a self,
        message: BoxedMessage,
        _: Option<Duration>,
    ) -> BoxedFuture<'a, ActorResult<BoxedMessage>> {
        self.send(message)
    }
    fn deliver<'a>(&'a self, message: BoxedMessage) -> BoxedFuture<'a, ActorResult<()>> {
        Box::pin(async move {
            self.record(&message);
            Ok(())
        })
    }
    fn stop<'a>(&'a self) -> BoxedFuture<'a, ActorResult<()>> {
        Box::pin(async { Ok(()) })
    }
    fn path(&self) -> String {
        "/echo".into()
    }
    fn is_alive<'a>(&'a self) -> BoxedFuture<'a, bool> {
        Box::pin(async { true })
    }
    fn clone_boxed(&self) -> BoxedActorRef {
        Box::new(self.clone())
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
#[async_trait::async_trait]
impl LocalLookup for Echo {
    async fn lookup(&self, path: &str) -> Option<BoxedActorRef> {
        (path == "/echo").then(|| Box::new(self.clone()) as BoxedActorRef)
    }
}

fn config(id: String, role: TopologyRole, advertisement: Option<&str>) -> RemoteConfig {
    let mut config = RemoteConfig::tcp(id, Some("127.0.0.1:0".parse().unwrap()))
        .with_insecure_development()
        .with_role(role);
    config.heartbeat_enabled = false;
    config.direct_addr = advertisement.map(str::to_owned);
    config
}
async fn connect(source: &Arc<RemoteActorSystem>, peer: &Arc<RemoteActorSystem>) {
    // Route-hint/DNS-style connection ownership, with no configured seed hiding
    // the active connection's endpoint in NodeTable::get.
    RemoteActorSystem::connect_weak_identity(
        &Arc::downgrade(source),
        &NodeAddr::tcp(&peer.config.node_id, peer.local_addr().unwrap()),
        false,
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        while !peer
            .missing_direct_connections(&[&source.config.node_id])
            .is_empty()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}
async fn retired(system: &RemoteActorSystem, sender: &FrameSender) {
    tokio::time::timeout(Duration::from_secs(3), async {
        while system
            .links_snapshot()
            .await
            .iter()
            .any(|(_, current, _)| current.same_connection(sender))
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("closed physical link did not retire");
}

#[tokio::test]
#[ignore = "requires PARROT_PRE_SERIAL_NODE pointing to a packaged node without direct serial support"]
async fn wide_direct_pre_extension_node_refuses_exhausted_tell_and_serves_echo() {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let binary = std::env::var_os("PARROT_PRE_SERIAL_NODE").unwrap();
    let mut cmd = tokio::process::Command::new(binary);
    for (k, _) in std::env::vars_os().filter(|(k, _)| k.to_string_lossy().starts_with("PARROT_")) {
        cmd.env_remove(k);
    }
    let mut child = cmd
        .env("PARROT_NODE_ID", "old-serial")
        .env("PARROT_BIND", "127.0.0.1:0")
        .env("PARROT_ACTORS", "echo")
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
                .expect("older node exited before readiness");
            if let Some(address) = line.strip_prefix("PARROT_NODE_READY=") {
                break address.parse().unwrap();
            }
        }
    })
    .await
    .unwrap();
    let source = RemoteActorSystem::new(
        RemoteConfig::tcp("mixed-source", Some("127.0.0.1:0".parse().unwrap())).with_knobs(
            crate::transport::RuntimeKnobs {
                direct_sequence_capacity: 1,
                ..Default::default()
            },
        ),
        Arc::new(Empty),
    )
    .unwrap();
    source.start().await.unwrap();
    let result = AssertUnwindSafe(async {
        source
            .connect(&NodeAddr::tcp("old-serial", address))
            .await
            .unwrap();
        let link = source.direct_sender_of("old-serial").unwrap();
        assert!(!link.direct_serial);
        {
            let mut table = source.seq_counters.lock().unwrap();
            table.seed("seed", u32::MAX / 2);
            assert_eq!(table.next("pin"), Some(u32::MAX / 2 + 1));
        }
        let path = "parrot://old-serial/user/echo";
        let refused = source
            .remote_ref(path)
            .unwrap()
            .deliver(Box::new(crate::ingress::TestAsk(8)))
            .await
            .unwrap_err();
        assert!(refused.to_string().contains("overloaded"), "{refused}");
        let cid = source.callbacks.next_cid();
        let (tx, rx) = tokio::sync::oneshot::channel();
        source
            .callbacks
            .insert_on(cid, "old-serial", tx, &link)
            .unwrap();
        let payload = parrot_api::message::serde_remote_serialize(&42u64).unwrap();
        link.send(Frame::ask(
            cid,
            path,
            "bin:deploy::NEcho#v1",
            payload.into(),
            None,
        ))
        .await
        .unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(3), rx)
            .await
            .unwrap()
            .unwrap();
        let crate::registry::ReplyPayload::Ok(bytes, key) = reply else {
            panic!("echo failed: {reply:?}");
        };
        assert_eq!(key, "bin:deploy::NEchoed#v1");
        assert_eq!(
            parrot_api::message::serde_remote_deserialize::<u64>(&bytes).unwrap(),
            42
        );
        assert!(source
            .direct_sender_of("old-serial")
            .unwrap()
            .same_connection(&link));
    })
    .catch_unwind()
    .await;
    source.shutdown().await.unwrap();
    child.kill().await.unwrap();
    child.wait().await.unwrap();
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test]
async fn wide_direct_tcp_recovers_exhausted_history_and_keeps_receiving_after_reconnect() {
    let source = RemoteActorSystem::new(
        RemoteConfig::tcp("wide-source", Some("127.0.0.1:0".parse().unwrap())).with_knobs(
            crate::transport::RuntimeKnobs {
                direct_sequence_capacity: 2,
                ..Default::default()
            },
        ),
        Arc::new(Empty),
    )
    .unwrap();
    let echo = Echo::default();
    let peer = RemoteActorSystem::new(
        RemoteConfig::tcp("wide-peer", Some("127.0.0.1:0".parse().unwrap())),
        Arc::new(echo.clone()),
    )
    .unwrap();
    peer.ingress
        .set_reorder_knobs(Duration::from_millis(10), 32);
    source.start().await.unwrap();
    peer.start().await.unwrap();
    let result = AssertUnwindSafe(async {
        connect(&source, &peer).await;
        let link = source.direct_sender_of("wide-peer").unwrap();
        assert!(!link.supports_ordered_tell());
        source
            .seq_counters
            .lock()
            .unwrap()
            .seed("seeded", u32::MAX / 2);
        let actor = source.remote_ref("parrot://wide-peer/echo").unwrap();
        for value in 1..=4 {
            if value == 2 {
                let mut table = source.seq_counters.lock().unwrap();
                for key in ["pin-a", "pin-b"] {
                    assert_eq!(table.next(key), Some(u32::MAX / 2 + 1));
                }
                assert_eq!(table.next("wide-peer"), None);
            }
            if value == 4 {
                link.close();
                retired(&source, &link).await;
                connect(&source, &peer).await;
                assert!(!source
                    .direct_sender_of("wide-peer")
                    .unwrap()
                    .same_connection(&link));
            }
            actor
                .deliver(Box::new(crate::ingress::TestAsk(value)))
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(3), async {
                while echo.0.lock().unwrap().len() < value as usize {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .unwrap();
        }
        assert_eq!(*echo.0.lock().unwrap(), [1, 2, 3, 4]);
        assert_eq!(source.seq_counters.lock().unwrap().len(), 2);
    })
    .catch_unwind()
    .await;
    source.shutdown().await.unwrap();
    peer.shutdown().await.unwrap();
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test]
async fn configured_direct_sequence_capacity_reclaims_and_resumes_over_tcp() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("parrot.toml");
    std::fs::write(&path, "[remote.node]\nnode_id='cursor-client'\nbind='127.0.0.1:0'\n[remote.transport]\ndirect_sequence_capacity=1\n").unwrap();
    let resolved = parrot_config::ParrotConfig::default()
        .load_file(path)
        .unwrap()
        .build()
        .unwrap();
    let client = RemoteActorSystem::new(
        RemoteConfig::from_resolved(&resolved).unwrap(),
        Arc::new(Empty),
    )
    .unwrap();
    let start_peer = |id: String, echo: Echo| async move {
        let peer = RemoteActorSystem::new(
            RemoteConfig::tcp(id, Some("127.0.0.1:0".parse().unwrap())),
            Arc::new(echo),
        )
        .unwrap();
        peer.ingress
            .set_reorder_knobs(Duration::from_millis(10), 32);
        peer.start().await.unwrap();
        peer
    };
    async fn wait_seen(echo: &Echo, values: &[u64]) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while echo.0.lock().unwrap().len() < values.len() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(echo.0.lock().unwrap().as_slice(), values);
    }
    let echo = Echo::default();
    let first = start_peer("cursor-first".into(), echo.clone()).await;
    client.start().await.unwrap();
    // Complete before the original receiver worker's 30-second idle retirement.
    let result = AssertUnwindSafe(tokio::time::timeout(Duration::from_secs(12), async {
        connect(&client, &first).await;
        let link = client.direct_sender_of("cursor-first").unwrap();
        assert!(!link.supports_ordered_tell());
        let actor = client.remote_ref("parrot://cursor-first/echo").unwrap();
        for n in [1, 2] {
            actor
                .deliver(Box::new(crate::ingress::TestAsk(n)))
                .await
                .unwrap();
        }
        wait_seen(&echo, &[1, 2]).await;
        link.close();
        retired(&client, &link).await;
        for n in 0..8 {
            let id = format!("sequence-peer-{n}");
            let seen = Echo::default();
            let other = start_peer(id.clone(), seen.clone()).await;
            connect(&client, &other).await;
            let r = client.remote_ref(&format!("parrot://{id}/echo")).unwrap();
            r.deliver(Box::new(crate::ingress::TestAsk(n)))
                .await
                .unwrap();
            wait_seen(&seen, &[n]).await;
            other.shutdown().await.unwrap();
            let counters = client.seq_counters.lock().unwrap();
            assert_eq!(counters.len(), 1);
            assert!(counters.get("cursor-first").is_none());
        }
        connect(&client, &first).await;
        for n in [3, 4] {
            actor
                .deliver(Box::new(crate::ingress::TestAsk(n)))
                .await
                .unwrap();
        }
        wait_seen(&echo, &[1, 2, 3, 4]).await;
        assert_eq!(client.seq_counters.lock().unwrap().len(), 1);
    }))
    .catch_unwind()
    .await;
    client.shutdown().await.unwrap();
    first.shutdown().await.unwrap();
    match result {
        Ok(timeout) => timeout.unwrap(),
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

#[tokio::test]
async fn cold_direct_tcp_receiver_delivers_the_senders_wrapping_stream() {
    let target_id = "cold-wrap-target";
    let source = RemoteActorSystem::new(
        config("cold-wrap-source".into(), TopologyRole::Normal, None),
        Arc::new(Empty),
    )
    .unwrap();
    let echo = Echo::default();
    let target = RemoteActorSystem::new(
        RemoteConfig::tcp(target_id, Some("127.0.0.1:0".parse().unwrap())),
        Arc::new(echo.clone()),
    )
    .unwrap();
    target
        .ingress
        .set_reorder_knobs(Duration::from_millis(100), 32);
    source.start().await.unwrap();
    target.start().await.unwrap();
    let result = AssertUnwindSafe(async {
        connect(&source, &target).await;
        assert!(!source
            .direct_sender_of(target_id)
            .unwrap()
            .supports_ordered_tell());
        let actor = source.remote_ref("parrot://cold-wrap-target/echo").unwrap();
        // Stand in for a sender that has already issued MAX-2 messages.
        source
            .seq_counters
            .lock()
            .unwrap()
            .seed(target_id, u32::MAX - 2);
        for value in 1..=4 {
            actor
                .deliver(Box::new(crate::ingress::TestAsk(value)))
                .await
                .unwrap();
        }
        tokio::time::timeout(Duration::from_secs(3), async {
            while echo.0.lock().unwrap().len() < 4 {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("cold peer lost a pre-wrap TELL");
        assert_eq!(*echo.0.lock().unwrap(), [1, 2, 3, 4]);
    })
    .catch_unwind()
    .await;
    source.shutdown().await.unwrap();
    target.shutdown().await.unwrap();
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test]
async fn legacy_direct_relay_and_reconnect_keep_the_direct_stream_contiguous() {
    let mut cfg = config("legacy-source".into(), TopologyRole::Normal, None);
    cfg.topology.mode = TopologyMode::Hybrid;
    cfg.topology.relay_fallback = true;
    let source = RemoteActorSystem::new(cfg, Arc::new(Empty)).unwrap();
    let local_peer = |id: &str, role| {
        RemoteConfig::tcp(id, Some("127.0.0.1:0".parse().unwrap())).with_role(role)
    };
    let hub = RemoteActorSystem::new(local_peer("legacy-hub", TopologyRole::Hub), Arc::new(Empty))
        .unwrap();
    let echo = Echo::default();
    let target = RemoteActorSystem::new(
        local_peer("legacy-target", TopologyRole::Normal),
        Arc::new(echo.clone()),
    )
    .unwrap();
    target
        .ingress
        .set_reorder_knobs(Duration::from_secs(60), 128);
    for node in [&hub, &target, &source] {
        node.start().await.unwrap();
    }
    let result = AssertUnwindSafe(async {
        connect(&target, &hub).await;
        connect(&source, &hub).await;
        connect(&source, &target).await;
        let direct = source.direct_sender_of("legacy-target").unwrap();
        assert!(!direct.supports_ordered_tell());
        assert!(!source
            .relay_sender("legacy-target")
            .unwrap()
            .supports_ordered_tell());
        let actor = source.remote_ref("parrot://legacy-target/echo").unwrap();
        let wait_for = |expected: Vec<u64>| {
            let echo = echo.clone();
            async move {
                tokio::time::timeout(Duration::from_secs(3), async {
                    while echo.0.lock().unwrap().len() < expected.len() {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("actor did not receive admitted TELL before the gap timeout");
                assert_eq!(*echo.0.lock().unwrap(), expected);
            }
        };
        actor
            .deliver(Box::new(crate::ingress::TestAsk(1)))
            .await
            .unwrap();
        wait_for(vec![1]).await;
        direct.close();
        retired(&source, &direct).await;
        assert_eq!(
            source.sender_of("legacy-target").unwrap().node_id(),
            "legacy-hub"
        );
        actor
            .deliver(Box::new(crate::ingress::TestAsk(2)))
            .await
            .unwrap();
        wait_for(vec![1, 2]).await;
        connect(&source, &target).await;
        assert!(!source
            .direct_sender_of("legacy-target")
            .unwrap()
            .same_connection(&direct));
        for value in [3, 4] {
            actor
                .deliver(Box::new(crate::ingress::TestAsk(value)))
                .await
                .unwrap();
        }
        wait_for(vec![1, 2, 3, 4]).await;
        assert_eq!(
            source.seq_counters.lock().unwrap().get("legacy-target"),
            Some(&3)
        );
    })
    .catch_unwind()
    .await;
    for node in [&source, &hub, &target] {
        node.shutdown().await.unwrap();
    }
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test]
async fn configured_cache_serves_large_directory_reply_then_reuses_space_over_tcp() {
    use crate::roles::directory::DirEntry;
    struct Directory(Mutex<DirEntry>);
    #[async_trait::async_trait]
    impl LocalLookup for Directory {
        async fn lookup(&self, _: &str) -> Option<BoxedActorRef> {
            None
        }
        async fn resolve_directory(&self, _: &str, _: u64) -> Result<Option<DirEntry>, String> {
            Ok(Some(self.0.lock().unwrap().clone()))
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("parrot.toml");
    std::fs::write(&path, "[remote.node]\nnode_id='cache-client'\nbind='127.0.0.1:0'\n[remote.transport]\nresolve_cache_bytes=512\nresolve_cache_capacity=1\n").unwrap();
    let resolved = parrot_config::ParrotConfig::default()
        .load_file(path)
        .unwrap()
        .build()
        .unwrap();
    let client = RemoteActorSystem::new(
        RemoteConfig::from_resolved(&resolved)
            .unwrap()
            .with_insecure_development(),
        Arc::new(Empty),
    )
    .unwrap();
    let directory = Arc::new(Directory(Mutex::new(DirEntry {
        endpoints: vec!["tcp://a:1".into()],
        version: 1,
        ttl_s: 60,
    })));
    let peer = RemoteActorSystem::new(
        config("cache-directory".into(), TopologyRole::Normal, None),
        directory.clone(),
    )
    .unwrap();
    client.start().await.unwrap();
    peer.start().await.unwrap();
    connect(&client, &peer).await;
    let sender = client.direct_sender_of("cache-directory").unwrap();
    let lookup = |key| {
        client
            .ingress
            .resolve_remote(&sender, key, 0, Duration::from_secs(3))
    };
    let cached = |key| {
        client
            .ingress
            .cached_resolve(&sender, key, std::time::Instant::now())
    };
    assert_eq!(lookup("first").await.unwrap().unwrap().version, 1);
    assert_eq!(cached("first").unwrap().0, ["tcp://a:1"]);
    let large = vec!["tcp://b:2".to_owned(); 64];
    *directory.0.lock().unwrap() = DirEntry {
        endpoints: large.clone(),
        version: 2,
        ttl_s: 60,
    };
    assert_eq!(lookup("first").await.unwrap().unwrap().endpoints, large);
    assert!(cached("first").is_none());
    *directory.0.lock().unwrap() = DirEntry {
        endpoints: vec!["tcp://c:3".into()],
        version: 3,
        ttl_s: 60,
    };
    assert_eq!(lookup("first").await.unwrap().unwrap().version, 3);
    assert_eq!(cached("first").unwrap().0, ["tcp://c:3"]);
    assert_eq!(lookup("second").await.unwrap().unwrap().version, 3);
    assert!(cached("first").is_none());
    assert_eq!(cached("second").unwrap().0, ["tcp://c:3"]);
    client.shutdown().await.unwrap();
    peer.shutdown().await.unwrap();
}

#[tokio::test]
async fn decode_budget_is_shared_with_handshakes_and_recovers_on_disconnect() {
    use crate::transport::{run_connection_owned, ConnParams, ConnSide, FrameCodec};
    use futures::{SinkExt, StreamExt};
    use tokio::io::AsyncWriteExt;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("parrot.toml");
    std::fs::write(&path, "[remote.node]\nnode_id='decode-source'\nbind='127.0.0.1:0'\n[remote.transport]\ndecode_bytes=512\n").unwrap();
    let resolved = parrot_config::ParrotConfig::default()
        .load_file(path)
        .unwrap()
        .build()
        .unwrap();
    let echo = Echo::default();
    let mut cfg = RemoteConfig::from_resolved(&resolved)
        .unwrap()
        .with_insecure_development();
    cfg.heartbeat_enabled = false;
    let source = RemoteActorSystem::new(cfg, Arc::new(echo.clone())).unwrap();
    let healthy = RemoteActorSystem::new(
        config("decode-healthy".into(), TopologyRole::Normal, None),
        Arc::new(Empty),
    )
    .unwrap();
    let joining = RemoteActorSystem::new(
        config("decode-joining".into(), TopologyRole::Normal, None),
        Arc::new(Empty),
    )
    .unwrap();
    for node in [&source, &healthy, &joining] {
        node.start().await.unwrap();
    }
    connect(&healthy, &source).await;
    let original = healthy.direct_sender_of("decode-source").unwrap();
    let wait = Duration::from_secs(3);

    // An eight-byte pipe makes progress past the prefix observable. The
    // legitimate frame cannot finish until this fixture supplies its tail.
    let (io, peer) = tokio::io::duplex(8);
    let params = ConnParams {
        side: ConnSide::Accept,
        local_addr: None,
        peer_addr: None,
        scheme: "mem",
        local_handshake: source.config.handshake(),
        inbound: source.inbound_tx.clone(),
        on_disconnect: Arc::new(|_| {}),
        shutdown: source.shutdown_tx.subscribe(),
        knobs: source.config.knobs,
    };
    let mut peer = tokio_util::codec::Framed::new(peer, FrameCodec);
    let hello = async {
        let mut body = bytes::BytesMut::new();
        HandshakeBody {
            node_id: "decode-fixture".into(),
            ..Default::default()
        }
        .encode_tlv(&mut body)
        .unwrap();
        peer.send(Frame::handshake(body.freeze())).await.unwrap();
        assert_eq!(
            peer.next().await.unwrap().unwrap().header.frame_type,
            crate::frame::frame_type::HANDSHAKE_ACK
        );
    };
    let (link, ()) = tokio::time::timeout(wait, async {
        tokio::join!(
            run_connection_owned(io, params, Some(&source.direct_connections)),
            hello
        )
    })
    .await
    .unwrap();
    let link = link.unwrap();
    let mut peer = peer.into_inner();
    let mut wire = bytes::BytesMut::new();
    Frame::tell(
        "/a",
        "t",
        bytes::Bytes::from(vec![1; 512 - 4 - crate::frame::BODY_FIXED_OVERHEAD - 3]),
    )
    .encode(&mut wire)
    .unwrap();
    assert_eq!(wire.len(), 512);
    tokio::time::timeout(wait, peer.write_all(&wire[..64]))
        .await
        .unwrap()
        .unwrap();
    let addr = NodeAddr::tcp("decode-source", source.local_addr().unwrap());
    let refused = tokio::time::timeout(wait, joining.connect(&addr))
        .await
        .unwrap();
    assert!(refused.is_err());
    assert!(joining.links_snapshot().await.is_empty());
    drop(peer);
    tokio::time::timeout(wait, link.closed)
        .await
        .unwrap()
        .unwrap();
    connect(&joining, &source).await;
    for (node, value) in [(&healthy, 11), (&joining, 12)] {
        let actor = node.remote_ref("parrot://decode-source/echo").unwrap();
        let reply = actor
            .send_with_timeout(Box::new(crate::ingress::TestAsk(value)), Some(wait))
            .await
            .unwrap();
        assert_eq!(
            reply.downcast_ref::<crate::ingress::TestAsk>().unwrap().0,
            value
        );
    }
    assert_eq!(*echo.0.lock().unwrap(), vec![11, 12]);
    assert!(original.same_connection(&healthy.direct_sender_of("decode-source").unwrap()));
    for node in [&source, &healthy, &joining] {
        node.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn node_outbound_budget_covers_pending_write_until_flush_or_disconnect() {
    use crate::transport::{run_connection_owned, ConnParams, ConnSide, FrameCodec};
    use futures::{SinkExt, StreamExt};
    use tokio::io::AsyncReadExt;

    for finish_write in [true, false] {
        let slow_frame = Frame::tell("/slow", "opaque", bytes::Bytes::from(vec![1; 4096]));
        let wire_len = slow_frame
            .validate_size(crate::frame::MAX_FRAME_LEN)
            .unwrap()
            + 4;
        let (frames, bytes) = if finish_write {
            (1, 2 * wire_len)
        } else {
            (4, wire_len)
        };
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("parrot.toml");
        std::fs::write(&config_path, format!("[remote.node]\nnode_id='budget-source'\nbind='127.0.0.1:0'\n[remote.transport]\noutbound_frames={frames}\noutbound_bytes={bytes}\n")).unwrap();
        let resolved = parrot_config::ParrotConfig::default()
            .load_file(config_path)
            .unwrap()
            .build()
            .unwrap();
        let mut src_config = RemoteConfig::from_resolved(&resolved)
            .unwrap()
            .with_insecure_development();
        src_config.heartbeat_enabled = false;
        let source = RemoteActorSystem::new(src_config, Arc::new(Empty)).unwrap();
        let echo = Echo::default();
        let target = RemoteActorSystem::new(
            config("budget-target".into(), TopologyRole::Normal, None),
            Arc::new(echo.clone()),
        )
        .unwrap();
        source.start().await.unwrap();
        target.start().await.unwrap();
        connect(&source, &target).await;
        let healthy = source.direct_sender_of("budget-target").unwrap();

        let (io, peer) = tokio::io::duplex(256);
        let params = ConnParams {
            side: ConnSide::Accept,
            local_addr: None,
            peer_addr: None,
            scheme: "mem",
            local_handshake: source.config.handshake(),
            inbound: source.inbound_tx.clone(),
            on_disconnect: Arc::new(|_| {}),
            shutdown: source.shutdown_tx.subscribe(),
            knobs: source.config.knobs,
        };
        let mut peer = tokio_util::codec::Framed::new(peer, FrameCodec);
        let hello = async {
            let mut body = bytes::BytesMut::new();
            HandshakeBody {
                node_id: "slow-writer".into(),
                ..Default::default()
            }
            .encode_tlv(&mut body)
            .unwrap();
            peer.send(Frame::handshake(body.freeze())).await.unwrap();
            assert_eq!(
                peer.next().await.unwrap().unwrap().header.frame_type,
                crate::frame::frame_type::HANDSHAKE_ACK
            );
        };
        let (link, ()) = tokio::join!(
            run_connection_owned(io, params, Some(&source.direct_connections)),
            hello
        );
        let link = link.unwrap();
        let mut peer = peer.into_inner();
        link.sender.send(slow_frame).await.unwrap();
        let mut prefix = [0; 4];
        let wait = Duration::from_secs(3);
        tokio::time::timeout(wait, peer.read_exact(&mut prefix))
            .await
            .unwrap()
            .unwrap();
        // The writer has dequeued this frame but cannot finish on a 256-byte pipe.
        let business = source.remote_ref("parrot://budget-target/echo").unwrap();
        let ask = |value| Box::new(crate::ingress::TestAsk(value)) as BoxedMessage;
        let denied = business.send_with_timeout(ask(10), Some(wait)).await;
        assert!(
            matches!(denied, Err(parrot_api::errors::ActorError::InternalError(detail)) if detail.starts_with("remote overloaded:"))
        );
        assert!(echo.0.lock().unwrap().is_empty());
        if finish_write {
            let mut body = vec![0; wire_len as usize - 4];
            tokio::time::timeout(wait, peer.read_exact(&mut body))
                .await
                .unwrap()
                .unwrap();
        } else {
            drop(peer);
            tokio::time::timeout(wait, link.closed)
                .await
                .unwrap()
                .unwrap();
        }
        let reply = tokio::time::timeout(wait, async {
            loop {
                match business.send_with_timeout(ask(11), Some(wait)).await {
                    Err(parrot_api::errors::ActorError::InternalError(detail))
                        if detail.starts_with("remote overloaded:") =>
                    {
                        tokio::task::yield_now().await
                    }
                    other => break other.unwrap(),
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(
            reply.downcast_ref::<crate::ingress::TestAsk>().unwrap().0,
            11
        );
        assert_eq!(*echo.0.lock().unwrap(), vec![11]);
        assert!(healthy.same_connection(&source.direct_sender_of("budget-target").unwrap()));
        source.shutdown().await.unwrap();
        target.shutdown().await.unwrap();
    }
}

struct Network {
    source: Arc<RemoteActorSystem>,
    first: Arc<RemoteActorSystem>,
    second: Arc<RemoteActorSystem>,
    target: Arc<RemoteActorSystem>,
    echo: Echo,
    old: FrameSender,
    latest: FrameSender,
}
impl Network {
    async fn new(
        same_node: bool,
        second_role: TopologyRole,
        second_address: Option<&str>,
        mode: TopologyMode,
    ) -> Self {
        let id = uuid::Uuid::new_v4();
        let mut source_config = config(format!("retire-source-{id}"), TopologyRole::Normal, None);
        source_config.topology.mode = mode;
        source_config.topology.relay_fallback = mode == TopologyMode::Hybrid;
        let source = RemoteActorSystem::new(source_config, Arc::new(Empty)).unwrap();
        let first = RemoteActorSystem::new(
            config(
                format!("retire-hub-{id}"),
                TopologyRole::Hub,
                Some("127.0.0.1:40001"),
            ),
            Arc::new(Empty),
        )
        .unwrap();
        let second_id = if same_node {
            first.config.node_id.clone()
        } else {
            format!("retire-other-{id}")
        };
        let second = RemoteActorSystem::new(
            config(second_id, second_role, second_address),
            Arc::new(Empty),
        )
        .unwrap();
        let echo = Echo::default();
        let target = RemoteActorSystem::new(
            config(format!("retire-target-{id}"), TopologyRole::Normal, None),
            Arc::new(echo.clone()),
        )
        .unwrap();
        for system in [&source, &first, &second, &target] {
            system.start().await.unwrap();
        }
        // The two hub listeners are real. The two DIRECT_ADDR strings are
        // deliberately distinct handshake metadata and are never dialed.
        connect(&target, &first).await;
        connect(&target, &second).await;
        connect(&source, &first).await;
        let old = source.direct_sender_of(&first.config.node_id).unwrap();
        connect(&source, &second).await;
        let latest = source.direct_sender_of(&second.config.node_id).unwrap();
        assert!(!old.same_connection(&latest));
        assert_eq!(source.links_snapshot().await.len(), 2);
        Self {
            source,
            first,
            second,
            target,
            echo,
            old,
            latest,
        }
    }
    async fn exchange(&self, value: u64) {
        let actor = self
            .source
            .remote_ref(&format!("parrot://{}/echo", self.target.config.node_id))
            .unwrap();
        self.exchange_with(&actor, value).await;
    }
    async fn exchange_with(&self, actor: &RemoteActorRef, value: u64) {
        let reply = actor
            .send_with_timeout(
                Box::new(crate::ingress::TestAsk(value)),
                Some(Duration::from_secs(2)),
            )
            .await
            .unwrap();
        assert_eq!(
            reply.downcast_ref::<crate::ingress::TestAsk>().unwrap().0,
            value
        );
        actor
            .deliver_with_ack(
                Box::new(crate::ingress::TestAsk(value + 1000)),
                Duration::from_secs(2),
            )
            .await
            .unwrap();
    }
    fn selected(&self, sender: &FrameSender) {
        assert!(
            self.source
                .relay_sender(&self.target.config.node_id)
                .is_some_and(|actual| actual.same_connection(sender)),
            "live authenticated relay alternative was not selected"
        );
    }
    async fn close_latest(&self) {
        self.latest.close();
        retired(&self.source, &self.latest).await;
    }
    fn address(&self, peer: &RemoteActorSystem, advertisement: Option<&str>) {
        assert_eq!(
            self.source.nodes.get(&peer.config.node_id).unwrap().0.addr,
            peer.local_addr().unwrap(),
            "node endpoint does not belong to surviving physical link"
        );
        let advertised = self
            .source
            .dial_addrs
            .lock()
            .unwrap()
            .get(&peer.config.node_id)
            .cloned();
        assert_eq!(
            advertised.as_deref(),
            advertisement,
            "advertised address does not belong to current live link"
        );
    }
    async fn finish(self) {
        for system in [&self.source, &self.first, &self.second, &self.target] {
            system.shutdown().await.unwrap();
        }
    }
}

async fn failover(same_node: bool, role: TopologyRole) {
    for mode in [TopologyMode::Hub, TopologyMode::Hybrid] {
        let network = Network::new(same_node, role, Some("127.0.0.1:40002"), mode).await;
        let result = AssertUnwindSafe(async {
            let actor = network
                .source
                .remote_ref(&format!("parrot://{}/echo", network.target.config.node_id))
                .unwrap();
            if same_node {
                network.selected(&network.latest);
            } else {
                // Addressing this hub selects its own physical link.
                let selected = network
                    .source
                    .relay_sender(&network.second.config.node_id)
                    .unwrap();
                assert!(selected.same_connection(&network.latest));
            }
            network.exchange_with(&actor, 11).await;
            network.close_latest().await;
            assert!(!network.old.is_closed());
            network.selected(&network.old);
            network.address(&network.first, Some("127.0.0.1:40001"));
            let cached = network
                .source
                .uplinks
                .read()
                .unwrap()
                .last()
                .unwrap()
                .clone();
            assert!(cached.same_connection(&network.old));
            network.exchange_with(&actor, 12).await;
            assert_eq!(*network.echo.0.lock().unwrap(), [11, 1011, 12, 1012]);
            let links = network.source.links_snapshot().await;
            assert_eq!(links.len(), 1);
            assert!(links[0].1.same_connection(&network.old));
            assert_eq!(links[0].2.get(), NodeState::Connected);
        })
        .catch_unwind()
        .await;
        network.finish().await;
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }
}
#[tokio::test]
async fn newest_duplicate_hub_retirement_restores_live_relay_and_business() {
    failover(true, TopologyRole::Hub).await;
}
#[tokio::test]
async fn newest_border_retirement_restores_older_hub_and_business() {
    failover(true, TopologyRole::Border).await;
}
#[tokio::test]
async fn newest_hub_retirement_restores_other_hub_and_business() {
    failover(false, TopologyRole::Hub).await;
}

#[tokio::test]
async fn relay_selection_has_no_gap_before_the_close_watcher_runs() {
    let network = Network::new(
        true,
        TopologyRole::Hub,
        Some("127.0.0.1:40002"),
        TopologyMode::Hub,
    )
    .await;
    let result = AssertUnwindSafe(async {
        network.latest.close();
        // No await: the watcher cannot have committed its cleanup yet.
        assert_eq!(network.source.links.read().unwrap().len(), 2);
        network.selected(&network.old);
        network.exchange(21).await;
        assert_eq!(*network.echo.0.lock().unwrap(), [21, 1021]);
    })
    .catch_unwind()
    .await;
    network.finish().await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test]
async fn ordinary_same_identity_link_is_not_a_replacement_uplink() {
    let network = Network::new(
        true,
        TopologyRole::Normal,
        Some("127.0.0.1:40002"),
        TopologyMode::Hub,
    )
    .await;
    let result = AssertUnwindSafe(async {
        network.selected(&network.old);
        network.exchange(31).await;
        network.old.close();
        retired(&network.source, &network.old).await;
        assert!(
            network.source.uplinks.read().unwrap().is_empty(),
            "retired uplink remained retained behind an ordinary link"
        );
        assert!(!network.source.has_live_uplink());
        assert!(network
            .source
            .remote_ref(&format!("parrot://{}/echo", network.target.config.node_id))
            .is_err());
        network.address(&network.second, Some("127.0.0.1:40002"));
        assert_eq!(*network.echo.0.lock().unwrap(), [31, 1031]);
    })
    .catch_unwind()
    .await;
    network.finish().await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test]
async fn registration_without_an_advertisement_retires_the_previous_address() {
    let network = Network::new(true, TopologyRole::Normal, None, TopologyMode::Hub).await;
    let result = AssertUnwindSafe(async {
        network.address(&network.second, None);
        network.close_latest().await;
        network.address(&network.first, Some("127.0.0.1:40001"));
        network.selected(&network.old);
        network.exchange(41).await;
        assert_eq!(*network.echo.0.lock().unwrap(), [41, 1041]);
    })
    .catch_unwind()
    .await;
    network.finish().await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test]
async fn retirement_restores_the_survivors_endpoint_and_advertisement() {
    let network = Network::new(
        true,
        TopologyRole::Normal,
        Some("127.0.0.1:40002"),
        TopologyMode::Hub,
    )
    .await;
    let result = AssertUnwindSafe(async {
        network.address(&network.second, Some("127.0.0.1:40002"));
        network.close_latest().await;
        network.address(&network.first, Some("127.0.0.1:40001"));
        network.exchange(51).await;
        assert_eq!(*network.echo.0.lock().unwrap(), [51, 1051]);
    })
    .catch_unwind()
    .await;
    network.finish().await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test]
async fn retiring_both_generations_releases_the_cached_uplink() {
    let network = Network::new(
        true,
        TopologyRole::Hub,
        Some("127.0.0.1:40002"),
        TopologyMode::Hub,
    )
    .await;
    let result = AssertUnwindSafe(async {
        network.close_latest().await;
        network.old.close();
        retired(&network.source, &network.old).await;
        assert!(network.source.links_snapshot().await.is_empty());
        assert!(
            network.source.uplinks.read().unwrap().is_empty(),
            "cached uplink outlived both physical connections"
        );
        assert!(network.source.dial_addrs.lock().unwrap().is_empty());
        assert!(network
            .source
            .nodes
            .get(&network.first.config.node_id)
            .is_none());
    })
    .catch_unwind()
    .await;
    network.finish().await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test]
async fn retiring_the_older_link_keeps_the_latest_metadata() {
    let network = Network::new(
        true,
        TopologyRole::Hub,
        Some("127.0.0.1:40002"),
        TopologyMode::Hub,
    )
    .await;
    let result = AssertUnwindSafe(async {
        network.old.close();
        retired(&network.source, &network.old).await;
        network.selected(&network.latest);
        network.address(&network.second, Some("127.0.0.1:40002"));
        network.exchange(61).await;
        assert_eq!(*network.echo.0.lock().unwrap(), [61, 1061]);
    })
    .catch_unwind()
    .await;
    network.finish().await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test]
async fn simultaneously_closed_generations_do_not_preserve_connection_ownership() {
    let network = Network::new(
        true,
        TopologyRole::Hub,
        Some("127.0.0.1:40002"),
        TopologyMode::Hub,
    )
    .await;
    let result = AssertUnwindSafe(async {
        let status = network
            .source
            .nodes
            .get(&network.first.config.node_id)
            .unwrap()
            .1;
        network.latest.close();
        network.old.close();
        assert_eq!(network.source.links.read().unwrap().len(), 2);
        assert!(!network.source.has_live_uplink());
        retired(&network.source, &network.latest).await;
        retired(&network.source, &network.old).await;
        assert_eq!(status.get(), NodeState::Disconnected);
        assert!(network
            .source
            .nodes
            .get(&network.first.config.node_id)
            .is_none());
        assert!(network.source.dial_addrs.lock().unwrap().is_empty());
        assert!(network.source.uplinks.read().unwrap().is_empty());
    })
    .catch_unwind()
    .await;
    network.finish().await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test]
async fn retiring_all_connections_preserves_configured_seed_ownership() {
    let network = Network::new(
        true,
        TopologyRole::Hub,
        Some("127.0.0.1:40002"),
        TopologyMode::Hub,
    )
    .await;
    let result = AssertUnwindSafe(async {
        let seed = NodeAddr::tcp(
            &network.first.config.node_id,
            "127.0.0.1:40003".parse().unwrap(),
        );
        network.source.nodes.add_seed(seed.clone());
        let status = network.source.nodes.get(&seed.node_id).unwrap().1;
        network.close_latest().await;
        let restored = network.source.nodes.get(&seed.node_id).unwrap().0;
        assert_eq!(restored, seed);
        assert_eq!(status.get(), NodeState::Connected);
        network.selected(&network.old);
        network.exchange(71).await;
        network.old.close();
        retired(&network.source, &network.old).await;
        let retained = network.source.nodes.get(&seed.node_id).unwrap().0;
        assert_eq!(retained, seed);
        assert_eq!(status.get(), NodeState::Disconnected);
        assert!(network.source.dial_addrs.lock().unwrap().is_empty());
        assert!(network.source.uplinks.read().unwrap().is_empty());
        assert_eq!(*network.echo.0.lock().unwrap(), [71, 1071]);
    })
    .catch_unwind()
    .await;
    network.finish().await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test]
async fn untrusted_tcp_hub_role_does_not_create_an_uplink() {
    let id = uuid::Uuid::new_v4();
    let mut local = RemoteConfig::tcp(format!("untrusted-source-{id}"), None);
    local.heartbeat_enabled = false;
    let source = RemoteActorSystem::new(local, Arc::new(Empty)).unwrap();
    let peer = RemoteActorSystem::new(
        config(format!("untrusted-hub-{id}"), TopologyRole::Hub, None),
        Arc::new(Empty),
    )
    .unwrap();
    source.start().await.unwrap();
    peer.start().await.unwrap();
    let result = AssertUnwindSafe(async {
        connect(&source, &peer).await;
        assert!(!source.has_live_uplink());
        assert!(source.uplinks.read().unwrap().is_empty());
        assert!(source.remote_ref("parrot://untrusted-target/echo").is_err());
    })
    .catch_unwind()
    .await;
    source.shutdown().await.unwrap();
    peer.shutdown().await.unwrap();
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test]
async fn route_hint_can_replace_closed_links_before_watchers_retire_them() {
    let network = Network::new(
        true,
        TopologyRole::Hub,
        Some("127.0.0.1:40002"),
        TopologyMode::Hybrid,
    )
    .await;
    let result = AssertUnwindSafe(async {
        network.latest.close();
        network.old.close();
        assert_eq!(network.source.links.read().unwrap().len(), 2);
        let router = SystemRelay {
            system: Arc::downgrade(&network.source),
            self_node: network.source.config.node_id.clone(),
        };
        crate::ingress::RelayRouter::on_hint(
            &router,
            &network.first.config.node_id,
            &network.first.local_addr().unwrap().to_string(),
        );
        let fresh = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Some(sender) = network
                    .source
                    .direct_sender_of(&network.first.config.node_id)
                {
                    break sender;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("closed registry entries suppressed a fresh route hint");
        assert!(!fresh.same_connection(&network.old));
        assert!(!fresh.same_connection(&network.latest));
        network.selected(&fresh);
        network.exchange(81).await;
        assert_eq!(*network.echo.0.lock().unwrap(), [81, 1081]);
    })
    .catch_unwind()
    .await;
    network.finish().await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}
