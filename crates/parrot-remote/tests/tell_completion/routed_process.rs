// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_remote::{
    routed_wire::RoutedWireEndpoint, tls::TlsConfig, topology::TopologyMode,
    wire_protection::WirePair, PeerAuthentication, TopologyRole,
};
use std::{net::SocketAddr, path::Path, process::Stdio};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdout, Command},
};

#[path = "../ordered_sessions/pki.rs"]
mod pki;

const HUB: &str = "hub.test";
const SOURCE: &str = "source.test";
const DEST: &str = "destination.test";
const PATH: &str = "parrot://destination.test/target";
const CASE: &str = "routed_process::completed_tell_across_native_processes";
const LIMIT: Duration = Duration::from_secs(10);

struct Endpoint(RoutedWireEndpoint);
#[async_trait::async_trait]
impl LocalLookup for Endpoint {
    async fn lookup(&self, path: &str) -> Option<BoxedActorRef> {
        (path == "/target").then(|| self.0.clone_boxed())
    }
}

fn config(id: &str, dir: &Path, transport: &str) -> RemoteConfig {
    let bind = Some("127.0.0.1:0".parse().unwrap());
    let cfg = match transport {
        "tcp" => RemoteConfig::tcp(id, bind),
        "quic" => RemoteConfig::quic(id, bind),
        _ => panic!("unknown test transport"),
    };
    let tls = TlsConfig::from_file_paths(
        &dir.join("cert.pem"),
        &dir.join("key.pem"),
        &dir.join("ca.pem"),
    )
    .unwrap();
    cfg.with_mtls(tls, [])
}

fn address(transport: &str, hub: SocketAddr) -> NodeAddr {
    match transport {
        "tcp" => NodeAddr::tcp(HUB, hub),
        "quic" => NodeAddr::quic(HUB, hub),
        _ => panic!("unknown test transport"),
    }
}

async fn child_node(id: &str, dir: &Path, transport: &str) {
    let cfg = config(id, dir, transport);
    let state = Arc::new(State::default());
    let system = if id == HUB {
        RemoteActorSystem::new(
            cfg.with_role(TopologyRole::Hub),
            Arc::new(Target(state.clone())),
        )
    } else {
        assert_eq!(id, DEST);
        let pair = WirePair::from_file(SOURCE.into(), &dir.join("pair.key")).unwrap();
        let endpoint =
            RoutedWireEndpoint::new(PATH, Arc::new(Target(state.clone())), pair).unwrap();
        RemoteActorSystem::new(cfg, Arc::new(Endpoint(endpoint)))
    }
    .unwrap();
    system.start().await.unwrap();
    if id == DEST {
        let hub = std::env::var("PARROT_TEST_ROUTED_HUB")
            .unwrap()
            .parse()
            .unwrap();
        system.connect(&address(transport, hub)).await.unwrap();
    }
    // libtest can leave the test name on an unterminated line in serial mode.
    println!("\nROUTED {}", system.local_addr().unwrap());
    let mut commands = BufReader::new(tokio::io::stdin()).lines();
    while let Some(cmd) = commands.next_line().await.unwrap() {
        match cmd.as_str() {
            "connected" => {
                tokio::time::timeout(LIMIT, async {
                    loop {
                        let links = system.links_snapshot().await;
                        if [SOURCE, DEST].iter().all(|node| {
                            links.iter().any(|(id, peer, _)| {
                                id == node
                                    && !peer.is_closed()
                                    && peer.authentication() == PeerAuthentication::MutualTls
                            })
                        }) {
                            break;
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
            }
            "started" => wait_count(&state.started, 1).await,
            "release" => state.release.add_permits(1),
            "fail" => {
                state.fail.store(1, Ordering::SeqCst);
                state.release.add_permits(1);
            }
            "stats" => {
                println!(
                    "ROUTED {} {} {}",
                    state.started.load(Ordering::SeqCst),
                    state.completed.load(Ordering::SeqCst),
                    state.admitted.load(Ordering::SeqCst)
                );
                continue;
            }
            _ => panic!("unknown command {cmd}"),
        }
        println!("ROUTED ok");
    }
    system.shutdown().await.unwrap();
}

struct Peer {
    child: Child,
    lines: Lines<BufReader<ChildStdout>>,
}
impl Peer {
    fn start(id: &str, dir: &Path, transport: &str, hub: Option<SocketAddr>) -> Self {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", CASE, "--nocapture"])
            .current_dir(dir)
            .env("PARROT_TEST_ROUTED_NODE", id)
            .env("PARROT_TEST_ROUTED_TRANSPORT", transport)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true);
        if let Some(addr) = hub {
            cmd.env("PARROT_TEST_ROUTED_HUB", addr.to_string());
        }
        let mut child = cmd.spawn().unwrap();
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        Self { child, lines }
    }
    async fn event(&mut self) -> String {
        tokio::time::timeout(LIMIT, async {
            while let Some(line) = self.lines.next_line().await.unwrap() {
                if let Some(value) = line.strip_prefix("ROUTED ") {
                    return value.to_owned();
                }
            }
            panic!("node exited before next event")
        })
        .await
        .unwrap()
    }
    async fn command(&mut self, cmd: &str) -> String {
        self.child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(format!("{cmd}\n").as_bytes())
            .await
            .unwrap();
        self.event().await
    }
    async fn stop(mut self) {
        drop(self.child.stdin.take());
        assert!(tokio::time::timeout(LIMIT, self.child.wait())
            .await
            .unwrap()
            .unwrap()
            .success());
    }
}

async fn exercise(transport: &str) {
    let tmp = tempfile::tempdir().unwrap();
    let ca = pki::Pki::new().with_hub(HUB);
    for id in [HUB, SOURCE, DEST] {
        let dir = tmp.path().join(id);
        std::fs::create_dir(&dir).unwrap();
        let tls = ca.node(id);
        for (name, data) in [
            ("cert.pem", tls.cert_pem),
            ("key.pem", tls.key_pem),
            ("ca.pem", tls.ca_pem),
        ] {
            std::fs::write(dir.join(name), data).unwrap();
        }
        if id != HUB {
            std::fs::write(dir.join("pair.key"), [8; 32]).unwrap();
        }
    }
    let source_dir = tmp.path().join(SOURCE);
    let mut hub = Peer::start(HUB, &tmp.path().join(HUB), transport, None);
    let addr = hub.event().await.parse().unwrap();
    let mut dest = Peer::start(DEST, &tmp.path().join(DEST), transport, Some(addr));
    let _: SocketAddr = dest.event().await.parse().unwrap();
    let mut cfg = config(SOURCE, &source_dir, transport);
    cfg.topology.mode = TopologyMode::Hub;
    let source = RemoteActorSystem::new(cfg, Arc::new(Target(Arc::default()))).unwrap();
    source.start().await.unwrap();
    source.connect(&address(transport, addr)).await.unwrap();
    assert_eq!(hub.command("connected").await, "ok");
    let key = WirePair::from_file(DEST.into(), &source_dir.join("pair.key")).unwrap();
    let actor = source.routed_wire_ref(PATH, key).unwrap();
    let mut tell = Box::pin(actor.deliver_with_ack(Box::new(Work(1)), LIMIT));
    tokio::select! {
        result = &mut tell => panic!("completion before handler release: {result:?}"),
        started = dest.command("started") => assert_eq!(started, "ok"),
    }
    assert_eq!(dest.command("stats").await, "1 0 0");
    assert!(tokio::time::timeout(Duration::from_millis(50), &mut tell)
        .await
        .is_err());
    assert_eq!(dest.command("release").await, "ok");
    tell.await.unwrap();
    assert_eq!(dest.command("stats").await, "1 1 0");
    assert_eq!(dest.command("fail").await, "ok");
    let error = actor
        .deliver_with_ack(Box::new(Work(2)), LIMIT)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("business failed"), "{error}");
    assert_eq!(dest.command("stats").await, "2 1 0");
    assert_eq!(hub.command("stats").await, "0 0 0");
    eprintln!("{transport} source={} hub={} destination={} started=2 completed=1 admission_only=0; handler failure returned",
              std::process::id(), hub.child.id().unwrap(), dest.child.id().unwrap());
    source.shutdown().await.unwrap();
    dest.stop().await;
    hub.stop().await;
}

#[tokio::test]
async fn completed_tell_across_native_processes() {
    if let Ok(id) = std::env::var("PARROT_TEST_ROUTED_NODE") {
        child_node(
            &id,
            &std::env::current_dir().unwrap(),
            &std::env::var("PARROT_TEST_ROUTED_TRANSPORT").unwrap(),
        )
        .await;
    } else {
        for transport in ["tcp", "quic"] {
            exercise(transport).await;
        }
    }
}
