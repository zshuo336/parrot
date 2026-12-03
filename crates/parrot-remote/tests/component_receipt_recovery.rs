// SPDX-License-Identifier: AGPL-3.0-only
#[allow(dead_code)]
#[path = "ordered_sessions/pki.rs"]
mod pki;
use parrot_api::{
    address::ActorRef,
    types::{ActorResult, BoxedActorRef, BoxedFuture, BoxedMessage},
};
use parrot_remote::{
    component_instance::{ComponentAddress, ComponentInstance, WireDrain},
    ingress::LocalLookup,
    tls::TlsConfig,
    NodeAddr, RemoteActorSystem, RemoteConfig,
};
use std::{
    net::SocketAddr,
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
        Arc, OnceLock,
    },
    time::Duration,
};

const TARGET: &str = "target.test";
const SOURCE: &str = "source.test";
const CLIENT: &str = "client.test";
const WAIT: Duration = Duration::from_secs(10);

#[derive(serde::Serialize, serde::Deserialize, parrot_api_derive::RemoteMessage)]
enum Command {
    Work,
    Inspect,
    Release,
    Replace,
}
impl parrot_api::Message for Command {
    type Result = Counts;
}
#[derive(serde::Serialize, serde::Deserialize, parrot_api_derive::RemoteMessage)]
struct Counts(usize, usize);
impl parrot_api::Message for Counts {
    type Result = ();
}

#[derive(Debug, Default)]
struct Counters {
    started: AtomicUsize,
    completed: AtomicUsize,
    release: tokio::sync::Notify,
    released: AtomicBool,
    replaced: AtomicBool,
}
#[derive(Debug, Clone, Default)]
struct Worker(Arc<Counters>);
#[async_trait::async_trait]
impl ActorRef for Worker {
    fn send<'a>(&'a self, msg: BoxedMessage) -> BoxedFuture<'a, ActorResult<BoxedMessage>> {
        Box::pin(async move {
            match *msg.downcast::<Command>().expect("fixture command") {
                Command::Work => {
                    let release = self.0.release.notified();
                    self.0.started.fetch_add(1, SeqCst);
                    if !self.0.released.load(SeqCst) {
                        release.await;
                    }
                    self.0.completed.fetch_add(1, SeqCst);
                }
                Command::Release => {
                    self.0.released.store(true, SeqCst);
                    self.0.release.notify_waiters();
                }
                Command::Replace => self.0.replaced.store(true, SeqCst),
                Command::Inspect => {}
            }
            Ok(Box::new(Counts(
                self.0.started.load(SeqCst),
                self.0.completed.load(SeqCst),
            )) as BoxedMessage)
        })
    }
    fn send_with_timeout<'a>(
        &'a self,
        msg: BoxedMessage,
        _: Option<Duration>,
    ) -> BoxedFuture<'a, ActorResult<BoxedMessage>> {
        self.send(msg)
    }
    fn deliver<'a>(&'a self, _: BoxedMessage) -> BoxedFuture<'a, ActorResult<()>> {
        panic!("completion must run business handler")
    }
    fn stop<'a>(&'a self) -> BoxedFuture<'a, ActorResult<()>> {
        Box::pin(async { Ok(()) })
    }
    fn path(&self) -> String {
        "/user/worker".into()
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
impl LocalLookup for Worker {
    async fn lookup(&self, path: &str) -> Option<BoxedActorRef> {
        (path == "/control").then(|| self.clone_boxed())
    }
    async fn lookup_component(
        &self,
        name: &str,
        generation: [u8; 16],
        path: &str,
    ) -> Option<BoxedActorRef> {
        let current = if name == "other" && self.0.replaced.load(SeqCst) {
            [2; 16]
        } else {
            [1; 16]
        };
        (matches!(name, "worker" | "other")
            && path == format!("/user/{name}")
            && generation == current)
            .then(|| self.clone_boxed())
    }
}

#[derive(Default)]
struct Wires {
    worker: OnceLock<ComponentInstance>,
    other: OnceLock<ComponentInstance>,
}
#[async_trait::async_trait]
impl LocalLookup for Wires {
    async fn lookup(&self, _: &str) -> Option<BoxedActorRef> {
        None
    }
    async fn lookup_wire(
        &self,
        name: &str,
        generation: [u8; 16],
        path: &str,
    ) -> Option<ComponentInstance> {
        if name != "reader" || generation != [7; 16] {
            return None;
        }
        match path {
            "/wiring/reader/worker" => self.worker.get().cloned(),
            "/wiring/reader/other" => self.other.get().cloned(),
            _ => None,
        }
    }
}
fn config(name: &str, tls: TlsConfig) -> RemoteConfig {
    RemoteConfig::tcp(name, Some("127.0.0.1:0".parse().unwrap())).with_mtls(tls, [])
}

#[tokio::test]
async fn component_wire_preserves_target_rejection_for_ask_and_tell() {
    let pki = pki::Pki::new();
    let worker = ComponentAddress {
        node: TARGET.into(),
        component: "worker".into(),
        generation: [1; 16],
        path: "/user/worker".into(),
    };
    let alias = ComponentAddress {
        node: SOURCE.into(),
        component: "reader".into(),
        generation: [7; 16],
        path: "/wiring/reader/worker".into(),
    };
    let restricted = |node, path: &str| {
        let mut cfg = config(node, pki.node(node));
        cfg.actor_acl = Some(parrot_config::actor_acl::ActorAcl(
            [(path.to_owned(), [CLIENT.into()].into())].into(),
        ));
        cfg
    };
    let wires = Arc::new(Wires::default());
    let worker_state = Worker::default();
    let target = RemoteActorSystem::new(
        restricted(TARGET, &worker.path),
        Arc::new(worker_state.clone()),
    )
    .unwrap();
    let source = RemoteActorSystem::new(restricted(SOURCE, &alias.path), wires.clone()).unwrap();
    let client =
        RemoteActorSystem::new(config(CLIENT, pki.node(CLIENT)), Arc::new(Wires::default()))
            .unwrap();
    for node in [&target, &source, &client] {
        node.start().await.unwrap();
    }
    let target_addr = NodeAddr::tcp(TARGET, target.local_addr().unwrap());
    client.connect(&target_addr).await.unwrap();
    source.connect(&target_addr).await.unwrap();
    client
        .connect(&NodeAddr::tcp(SOURCE, source.local_addr().unwrap()))
        .await
        .unwrap();
    assert!(wires.worker.set(worker.connect(&source).unwrap()).is_ok());
    let direct = worker.connect(&client).unwrap();
    direct.tell(Box::new(Command::Release), WAIT).await.unwrap();
    direct.ask(Box::new(Command::Work), WAIT).await.unwrap();
    let via = alias.connect(&client).unwrap();
    let (ask, tell) = tokio::join!(
        via.ask(Box::new(Command::Work), WAIT),
        via.tell(Box::new(Command::Work), WAIT)
    );
    for error in [
        ask.err().expect("forwarded ASK rejection"),
        tell.expect_err("forwarded TELL rejection"),
    ] {
        assert!(
            matches!(error, parrot_api::errors::ActorError::MessageHandlingError(ref detail)
            if detail == "forbidden: actor access denied"),
            "{error:?}"
        );
    }
    assert_eq!(worker_state.0.started.load(SeqCst), 1);
    assert_eq!(worker_state.0.completed.load(SeqCst), 1);
    for node in [&client, &source, &target] {
        node.shutdown().await.unwrap();
    }
}

async fn start_target(tls: TlsConfig) -> Arc<RemoteActorSystem> {
    let target = RemoteActorSystem::new(config(TARGET, tls), Arc::new(Worker::default())).unwrap();
    target.start().await.unwrap();
    target
}
async fn exercise(target_addr: SocketAddr, source_tls: TlsConfig, client_tls: TlsConfig) {
    let wires = Arc::new(Wires::default());
    let mut cfg = config(SOURCE, source_tls);
    cfg.actor_acl = Some(parrot_config::actor_acl::ActorAcl(
        ["worker", "other"]
            .into_iter()
            .map(|name| (format!("/wiring/reader/{name}"), [CLIENT.into()].into()))
            .collect(),
    ));
    let source = RemoteActorSystem::new(cfg, wires.clone()).unwrap();
    let client =
        RemoteActorSystem::new(config(CLIENT, client_tls), Arc::new(Wires::default())).unwrap();
    source.start().await.unwrap();
    client.start().await.unwrap();
    let target = NodeAddr::tcp(TARGET, target_addr);
    source.connect(&target).await.unwrap();
    client
        .connect(&NodeAddr::tcp(SOURCE, source.local_addr().unwrap()))
        .await
        .unwrap();
    let drain = WireDrain::default();
    let stale = WireDrain::default();
    for (name, gate, entry) in [
        ("worker", &drain, &wires.worker),
        ("other", &stale, &wires.other),
    ] {
        let address = ComponentAddress {
            node: TARGET.into(),
            component: name.into(),
            generation: [1; 16],
            path: format!("/user/{name}"),
        };
        assert!(entry
            .set(
                address
                    .connect(&source)
                    .unwrap()
                    .with_source_drain(gate.clone())
            )
            .is_ok());
    }
    let alias = |name| {
        ComponentAddress {
            node: SOURCE.into(),
            component: "reader".into(),
            generation: [7; 16],
            path: format!("/wiring/reader/{name}"),
        }
        .connect(&client)
        .unwrap()
    };
    let worker = alias("worker");
    let other = alias("other");
    let control = |command| {
        let actor = source.remote_ref("parrot://target.test/control").unwrap();
        async move {
            *actor
                .send_with_timeout(Box::new(command), Some(WAIT))
                .await
                .unwrap()
                .downcast::<Counts>()
                .unwrap()
        }
    };
    let (_, ask, tell, third) = tokio::join!(
        async {
            loop {
                if control(Command::Inspect).await.0 == 3 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
            let conn = source
                .links_snapshot()
                .await
                .into_iter()
                .find(|(n, _, _)| n == TARGET)
                .unwrap()
                .1;
            conn.close();
            conn.closed().await;
        },
        worker.ask(Box::new(Command::Work), WAIT),
        worker.tell(Box::new(Command::Work), WAIT),
        other.ask(Box::new(Command::Work), WAIT),
    );
    assert!(ask.is_err() && tell.is_err() && third.is_err());
    drain.close();
    stale.close();
    source.connect(&target).await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(200), drain.wait())
            .await
            .is_err(),
        "target workers still running"
    );
    assert!(!drain.is_drained());
    control(Command::Release).await;
    assert!(tokio::time::timeout(WAIT, drain.wait()).await.unwrap());
    let counts = loop {
        let counts = control(Command::Inspect).await;
        if counts.1 == 3 {
            break counts;
        }
        tokio::task::yield_now().await;
    };
    assert_eq!((counts.0, counts.1), (3, 3));
    control(Command::Replace).await;
    assert!(
        !stale.wait().await,
        "a replaced target cannot confirm the original generation"
    );
    assert!(!stale.is_drained());
    assert!(drain.is_drained());
    assert!(source.callbacks.is_empty());
    eprintln!("three original calls completed once; ASK and TELL receipts recovered; replacement generation remained unknown");
    client.shutdown().await.unwrap();
    source.shutdown().await.unwrap();
}

#[tokio::test]
async fn lost_forward_replies_are_recovered_after_reconnect() {
    let pki = pki::Pki::new();
    let target = start_target(pki.node(TARGET)).await;
    tokio::time::timeout(
        Duration::from_secs(35),
        exercise(
            target.local_addr().unwrap(),
            pki.node(SOURCE),
            pki.node(CLIENT),
        ),
    )
    .await
    .unwrap();
    target.shutdown().await.unwrap();
}
fn credentials(dir: &Path, name: &str) -> TlsConfig {
    TlsConfig {
        ca_pem: std::fs::read(dir.join("ca.pem")).unwrap(),
        cert_pem: std::fs::read(dir.join(format!("{name}.crt"))).unwrap(),
        key_pem: std::fs::read(dir.join(format!("{name}.key"))).unwrap(),
    }
}
#[tokio::test]
#[ignore = "physical fixture: ephemeral certificates and local address exchange"]
async fn physical_target() {
    let dir = std::path::PathBuf::from(std::env::var_os("PARROT_RECEIPT_EXCHANGE").unwrap());
    let target = start_target(credentials(&dir, TARGET)).await;
    std::fs::write(
        dir.join("address"),
        target.local_addr().unwrap().to_string(),
    )
    .unwrap();
    tokio::time::timeout(Duration::from_secs(90), async {
        while !dir.join("done").exists() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
    target.shutdown().await.unwrap();
}
#[tokio::test]
#[ignore = "physical fixture: authenticated TCP forward to separate host"]
async fn physical_source() {
    let dir = std::path::PathBuf::from(std::env::var_os("PARROT_RECEIPT_EXCHANGE").unwrap());
    let addr = std::env::var("PARROT_RECEIPT_TARGET")
        .unwrap()
        .parse()
        .unwrap();
    tokio::time::timeout(
        Duration::from_secs(45),
        exercise(addr, credentials(&dir, SOURCE), credentials(&dir, CLIENT)),
    )
    .await
    .unwrap();
}
