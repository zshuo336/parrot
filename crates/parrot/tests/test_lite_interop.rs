//! Rust ↔ TS(parrot-lite) 握手协商互测（DEV_03 §2.4——CI matrix 形态）。
//!
//! 正式门禁：独立临时目录编译 TypeScript，再启动 Node 原生 TCP 客户端
//! 对拉本测试内启动的 TCP echo 节点。
//!
//! 前置：cd interop/typescript-lite && npm ci
//! 跑法：cargo test --locked -p parrot --test test_lite_interop -- --nocapture

#[path = "support/delivery_relay.rs"]
mod delivery_relay;

mod erlang_cpp_delivery {
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires Erlang sender BEAMs and a compiled C++ mTLS ledger receiver"]
    async fn sender_to_callback() {
        super::delivery_relay::run(
            "erlang",
            "cpp",
            "python3",
            "erlang/tests/run_cpp_delivery.py",
        )
        .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the JVM sender and a built TypeScript lite package"]
async fn jvm_to_typescript_callback() {
    delivery_relay::run(
        "jvm",
        "ts",
        "node",
        "typescript-lite/tests/integration/jvm_delivery_ledger.mjs",
    )
    .await;
}
#[path = "support/network.rs"]
mod network_support;
#[path = "support/python_delivery.rs"]
mod python_delivery;
#[path = "support/ts_completion.rs"]
mod ts_completion;
#[path = "support/ts_durable.rs"]
mod ts_durable;
#[path = "support/ts_inbox.rs"]
mod ts_inbox;

use std::sync::Arc;
use std::time::Duration;

use parrot::system::ParrotActorSystem;
use parrot::thread::config::ThreadActorConfig;
use parrot::thread::context::ThreadContext;
use parrot::thread::system::ThreadActorSystem;
use parrot_api::actor::{Actor, EmptyConfig};
use parrot_api::address::{ActorPath, ActorRef};
use parrot_api::system::{ActorSystem, ActorSystemConfig};
use parrot_api::types::{ActorResult, BoxedFuture, BoxedMessage};
use parrot_remote::{LocalLookup, RemoteActorSystem, RemoteConfig};

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct LiteEcho(pub Vec<u8>);

macro_rules! reg {
    ($t:ty, $key:literal) => {
        parrot_api::message::inventory::submit! {
            parrot_api::message::CodecRegistration {
                type_key: $key,
                type_id: std::any::TypeId::of::<$t>(),
                encode: |msg: &BoxedMessage| {
                    let m = msg.downcast_ref::<$t>().ok_or(concat!("downcast ", $key))?;
                    Ok(m.0.clone())
                },
                decode: |b: &[u8]| {
                    Ok(Box::new(<$t>::from_bytes(b.to_vec())) as BoxedMessage)
                },
            }
        }
    };
}

impl LiteEcho {
    fn from_bytes(b: Vec<u8>) -> Self {
        LiteEcho(b)
    }
}

reg!(LiteEcho, "bin:u:Echo");

struct EchoActor;

impl Actor for EchoActor {
    type Config = EmptyConfig;
    type Context = ThreadContext<Self>;
    fn receive_message<'a>(
        &'a mut self,
        msg: BoxedMessage,
        _ctx: &'a mut Self::Context,
    ) -> BoxedFuture<'a, ActorResult<BoxedMessage>> {
        Box::pin(async move {
            if let Some(LiteEcho(v)) = msg.downcast_ref::<LiteEcho>() {
                return Ok(Box::new(LiteEcho(v.clone())) as BoxedMessage);
            }
            Err(parrot_api::errors::ActorError::MessageHandlingError(
                "unhandled".into(),
            ))
        })
    }
    fn state(&self) -> parrot_api::actor::ActorState {
        parrot_api::actor::ActorState::Running
    }
}

struct Lookup {
    facade: Arc<ParrotActorSystem>,
}

#[path = "support/lite_tls.rs"]
mod lite_tls;
use lite_tls::tls_test_nodes;
#[path = "support/durable_counter.rs"]
mod durable_counter;

#[async_trait::async_trait]
impl LocalLookup for Lookup {
    async fn lookup(&self, path: &str) -> Option<Box<dyn ActorRef>> {
        self.facade.get_actor(&ActorPath::placeholder(path)).await
    }
}

async fn compile_lite() -> (std::path::PathBuf, tempfile::TempDir) {
    let source =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../interop/typescript-lite");
    let build = tempfile::tempdir().unwrap();
    std::fs::write(build.path().join("package.json"), r#"{"type":"module"}"#).unwrap();
    let compilation = tokio::time::timeout(
        Duration::from_secs(30),
        tokio::process::Command::new("node")
            .arg(source.join("node_modules/typescript/bin/tsc"))
            .arg("-p")
            .arg(source.join("tsconfig.json"))
            .arg("--outDir")
            .arg(build.path())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("TypeScript compilation timed out")
    .expect("Node and npm ci dependencies are required");
    assert!(
        compilation.status.success(),
        "TypeScript compile failed: {}{}",
        String::from_utf8_lossy(&compilation.stdout),
        String::from_utf8_lossy(&compilation.stderr)
    );
    (source, build)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Node with node:sqlite; run make check-ts-inbox"]
async fn sqlite_inbox_restarts_with_rust_outbox() {
    let (source, build) = compile_lite().await;
    tokio::time::timeout(
        Duration::from_secs(30),
        ts_inbox::restart(&source, build.path()),
    )
    .await
    .expect("TypeScript SQLite recovery deadline");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lite_handshake_negotiation_with_rust() {
    if let Some(dir) = std::env::var_os("PARROT_TS_DURABLE_TEST_PEER") {
        durable_counter::peer(
            std::path::Path::new(&dir),
            std::env::var_os("PARROT_TS_TEST_EXIT_AFTER_COMMIT").is_some(),
        )
        .await;
        return;
    }
    if network_support::skip_tcp("TypeScript TCP interop") {
        return;
    }
    let (source, build) = compile_lite().await;
    let facade = Arc::new(
        ParrotActorSystem::new(ActorSystemConfig::default())
            .await
            .unwrap(),
    );
    let ts = ThreadActorSystem::shared(Default::default());
    facade
        .register_thread_system("eng".into(), ts.clone(), true)
        .await
        .unwrap();
    ts.spawn_at(EchoActor, "/user/echo", None, ThreadActorConfig::default())
        .await
        .unwrap();

    let bind: std::net::SocketAddr = "127.0.0.1:0".parse().unwrap();
    let mut cfg = RemoteConfig::tcp("interop-lite-rust", Some(bind));
    cfg.extra_caps = parrot_remote::handshake::caps::PB; // lite pb-only
    let lookup = Arc::new(Lookup { facade });
    let server = Arc::new(RemoteActorSystem::new(cfg, lookup.clone()).unwrap());
    server.start().await.unwrap();
    let port = server.local_addr().expect("bound").port();
    println!("PARROT_LITE_PORT={port}");

    // Run against this test's fresh build, never an existing dist artifact.
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../interop/typescript-lite/tests/interop_with_rust.mjs");
    assert!(
        manifest.exists(),
        "lite interop script missing: {}",
        manifest.display()
    );
    let out = tokio::time::timeout(
        Duration::from_secs(30),
        tokio::process::Command::new("node")
            .arg(manifest)
            .arg(port.to_string())
            .arg(build.path())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("Node interop exceeded 30 seconds")
    .expect("spawn node");
    let stdout = String::from_utf8_lossy(&out.stdout);
    print!("{stdout}");
    eprintln!("{}", String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "lite interop script failed");
    assert!(stdout.contains("LITE-INTEROP PASS"));

    server.shutdown().await.expect("retire Rust peer");

    let mut nodes = tls_test_nodes(&[
        ("rust.test", "rust.test"),
        ("reader.test", "reader.test"),
        ("guest.test", "guest.test"),
        ("other.test", "guest.test"),
        ("guest.test", "other.test"),
    ])
    .into_iter();
    let mut secure =
        RemoteConfig::tcp("rust.test", Some(bind)).with_mtls(nodes.next().unwrap(), []);
    secure.extra_caps = parrot_remote::handshake::caps::PB;
    secure.actor_acl = Some(parrot_config::actor_acl::ActorAcl(
        ["/user/echo", "/user/forward"]
            .map(|path| (path.into(), ["reader.test".into()].into()))
            .into(),
    ));
    let server = RemoteActorSystem::new(secure, lookup).unwrap();
    let effects = tempfile::tempdir().unwrap();
    ts.spawn_at(
        ts_completion::Forwarder::new(&server, effects.path()),
        "/user/forward",
        None,
        ThreadActorConfig::default(),
    )
    .await
    .unwrap();
    server.start().await.unwrap();
    let pem = |bytes: Vec<u8>| String::from_utf8(bytes).unwrap();
    let clients: Vec<_> = nodes
        .map(|node| {
            serde_json::json!({
                "ca": pem(node.ca_pem), "cert": pem(node.cert_pem), "key": pem(node.key_pem),
                "serverName": "rust.test",
            })
        })
        .collect();
    let fixture = tempfile::NamedTempFile::new().unwrap();
    serde_json::to_writer(
        fixture.as_file(),
        &serde_json::json!({
            "credentials": clients,
            "otherCa": pem(tls_test_nodes(&[("other.test", "other.test")]).pop().unwrap().ca_pem),
        }),
    )
    .unwrap();
    let soak_seconds = std::env::var("PARROT_TS_FULL_ASK_SECONDS")
        .map(|value| {
            value
                .parse::<u64>()
                .expect("invalid TypeScript soak duration")
        })
        .unwrap_or(0);
    assert!(
        soak_seconds <= 3600,
        "TypeScript soak duration exceeds one hour"
    );
    let result = tokio::time::timeout(
        Duration::from_secs(40 + soak_seconds),
        tokio::process::Command::new("node")
            .arg(source.join("tests/mtls_with_rust.mjs"))
            .arg(server.local_addr().unwrap().port().to_string())
            .arg(build.path())
            .arg(fixture.path())
            .arg(effects.path())
            .arg(soak_seconds.to_string())
            .kill_on_drop(true)
            .output(),
    )
    .await;
    server
        .shutdown()
        .await
        .expect("retire authenticated Rust peer");
    let out = result.expect("mTLS deadline").expect("start Node");
    print!("{}", String::from_utf8_lossy(&out.stdout));
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stdout.ends_with(b"LITE-MTLS PASS\n"));
    ts_durable::restart(&source, build.path()).await;
}

/// Rust 侧自环（不依赖 node——CI 基线）：echo 语义回归锚点。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lite_echo_selftest() {
    let facade = Arc::new(
        ParrotActorSystem::new(ActorSystemConfig::default())
            .await
            .unwrap(),
    );
    let ts = ThreadActorSystem::shared(Default::default());
    facade
        .register_thread_system("eng".into(), ts.clone(), true)
        .await
        .unwrap();
    ts.spawn_at(EchoActor, "/user/echo", None, ThreadActorConfig::default())
        .await
        .unwrap();
    let echo = facade
        .get_actor(&ActorPath::placeholder("/user/echo"))
        .await
        .unwrap();
    let r = tokio::time::timeout(
        Duration::from_secs(3),
        echo.send(Box::new(LiteEcho(vec![1, 2, 3]))),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(r.downcast_ref::<LiteEcho>().unwrap().0, vec![1, 2, 3]);
}
