//! Real Admin deployment through authenticated TCP/QUIC to the stock executable.
#![cfg(feature = "wasm")]
use parrot_api::{address::ActorRefExt, types::BoxedActorRef};
use parrot_node::{WasmAsk, WasmTell};
use parrot_remote::{
    admin_v2::{AdminArtifactRef, AdminInstancePolicy, ComponentDeploy},
    LocalLookup, NodeAddr, RemoteActorSystem, RemoteConfig,
};
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt};
#[cfg(unix)]
#[path = "wasm_admin/activation.rs"]
mod activation;
#[cfg(unix)]
#[path = "support/blocked_output.rs"]
mod blocked_output;
#[cfg(unix)]
#[path = "wasm_admin/cli_recovery.rs"]
mod cli_recovery;
#[path = "wasm_admin/descendants.rs"]
mod descendants;
#[path = "wasm_admin/manifest_wiring.rs"]
mod manifest_wiring;
#[cfg(unix)]
#[path = "wasm_admin/mirror_colocated.rs"]
mod mirror_colocated;
#[cfg(unix)]
#[path = "wasm_admin/mirror_generation.rs"]
mod mirror_generation;
#[cfg(unix)]
#[path = "wasm_admin/mirror_ledger.rs"]
mod mirror_ledger;
#[cfg(unix)]
#[path = "wasm_admin/mirror_path_journal.rs"]
mod mirror_path_journal;
#[cfg(unix)]
#[path = "wasm_admin/mirror_path_observations.rs"]
mod mirror_path_observations;
#[cfg(unix)]
#[path = "wasm_admin/mirror_receipt_benchmark.rs"]
mod mirror_receipt_benchmark;
#[cfg(unix)]
#[path = "wasm_admin/mirror_target_crash.rs"]
mod mirror_target_crash;
#[cfg(unix)]
#[path = "wasm_admin/mirror_target_journal.rs"]
mod mirror_target_journal;
#[cfg(unix)]
#[path = "wasm_admin/mirror_upgrade.rs"]
mod mirror_upgrade;
#[cfg(unix)]
#[path = "wasm_admin/recovery.rs"]
mod recovery;
#[path = "wasm_admin/staging.rs"]
mod staging;

struct Empty;
#[async_trait::async_trait]
impl LocalLookup for Empty {
    async fn lookup(&self, _: &str) -> Option<BoxedActorRef> {
        None
    }
}
struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let p = std::env::temp_dir().join(format!(
            "parrot-wasm-admin-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&p).unwrap();
        Self(p)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn component() -> ComponentDeploy {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../parrot-wasm/tests/fixtures/fixture-component.wasm")
        .canonicalize()
        .unwrap();
    ComponentDeploy {
        name: "wasm-service-2026".into(),
        version: "2.3.4".into(),
        artifact: AdminArtifactRef::Wasm {
            digest: "sha256:6d3140b431d842807cb9e3e0ffe34d2e1e1138af946164f3cb350202ac00788e"
                .into(),
            uri: url::Url::from_file_path(path).unwrap().into(),
        },
        instances: AdminInstancePolicy::Pool { count: 2 },
        config: Some(
            "label = '远端配置'\n[nested]\nlimit = 7\n"
                .as_bytes()
                .into(),
        ),
    }
}
async fn ask(actor: &BoxedActorRef, key: &str, payload: &[u8]) -> Vec<u8> {
    actor
        .ask(WasmAsk {
            type_key: key.into(),
            payload: payload.into(),
        })
        .await
        .unwrap()
        .0
}

fn issue_credentials(temp: &Temp) -> impl Fn(&str) -> parrot_remote::tls::TlsConfig + '_ {
    let mut params = rcgen::CertificateParams::default();
    params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let key = rcgen::KeyPair::generate().unwrap();
    let ca = params.self_signed(&key).unwrap().pem();
    let issuer = rcgen::Issuer::new(params, key);
    std::fs::write(temp.0.join("ca.pem"), &ca).unwrap();
    move |name: &str| {
        let mut params = rcgen::CertificateParams::new(vec![name.into()]).unwrap();
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, name);
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = params.signed_by(&key, &issuer).unwrap().pem();
        std::fs::write(temp.0.join(format!("{name}.crt")), &cert).unwrap();
        std::fs::write(temp.0.join(format!("{name}.key")), key.serialize_pem()).unwrap();
        parrot_remote::tls::TlsConfig {
            cert_pem: cert.into_bytes(),
            key_pem: key.serialize_pem().into_bytes(),
            ca_pem: ca.as_bytes().into(),
        }
    }
}

async fn external_peer(temp: &Temp, name: &str) -> NodeAddr {
    let exchange = PathBuf::from(std::env::var_os("PARROT_NATIVE_PEER_EXCHANGE").unwrap());
    for file in [
        "ca.pem".to_string(),
        format!("{name}.crt"),
        format!("{name}.key"),
    ] {
        std::fs::copy(temp.0.join(&file), exchange.join(file)).unwrap();
    }
    std::fs::write(exchange.join("ready"), b"ready").unwrap();
    let port = tokio::time::timeout(Duration::from_secs(90), async {
        loop {
            match std::fs::read_to_string(exchange.join("port")) {
                Ok(port) => break port.trim().parse::<u16>().unwrap(),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                Err(e) => panic!("read forwarded endpoint: {e}"),
            }
        }
    })
    .await
    .expect("external native node did not start");
    NodeAddr {
        node_id: name.into(),
        identity_is_explicit: true,
        scheme: "tcp".into(),
        addr: ([127, 0, 0, 1], port).into(),
    }
}

async fn authenticated_process(scheme: &str) {
    let temp = Temp::new();
    let credentials = issue_credentials(&temp);
    let _server = credentials("wasm-node.test");
    let _second = credentials("second-node.test");
    let _controller = credentials("deploy.test");
    let operator = credentials("operator.test");
    let ordinary = credentials("ordinary.test");
    let (mut child, address) = start_node(&temp, "wasm-node.test", scheme, None).await;
    let (mut second_child, second_address) =
        start_node(&temp, "second-node.test", scheme, Some(&address)).await;
    let config = |name| {
        if scheme == "tcp" {
            RemoteConfig::tcp(name, Some("127.0.0.1:0".parse().unwrap()))
        } else {
            RemoteConfig::quic(name, Some("127.0.0.1:0".parse().unwrap()))
        }
    };
    let client = RemoteActorSystem::new(
        config("operator.test").with_mtls(operator, []),
        Arc::new(Empty),
    )
    .unwrap();
    let unauthorized = RemoteActorSystem::new(
        config("ordinary.test").with_mtls(ordinary, []),
        Arc::new(Empty),
    )
    .unwrap();
    client.start().await.unwrap();
    unauthorized.start().await.unwrap();
    for peer in [&client, &unauthorized] {
        for addr in [&address, &second_address] {
            tokio::time::timeout(Duration::from_secs(10), peer.connect(addr))
                .await
                .unwrap()
                .unwrap();
            peer.component_peer(&addr.node_id).unwrap();
        }
    }
    reconcile_placement(&client, &unauthorized, &temp, [&address, &second_address]).await;
    #[cfg(unix)]
    for policy in [
        AdminInstancePolicy::Singleton,
        AdminInstancePolicy::Pool { count: 3 },
    ] {
        exercise_wire_drain(&client, &unauthorized, child.id().unwrap(), policy).await;
    }
    exercise_admin(&client, &unauthorized).await;
    let stale = client.component_peer("second-node.test").unwrap();
    stop_node(&mut second_child, "original source").await;
    let (mut replacement, replacement_address) =
        start_node(&temp, "second-node.test", scheme, Some(&address)).await;
    tokio::time::timeout(
        Duration::from_secs(10),
        client.connect(&replacement_address),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(stale.check_connection().is_err());
    assert!(stale.deploy(component()).await.is_err());
    let err = client
        .component_peer("second-node.test")
        .unwrap()
        .status("/user/wasm-service-2026")
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            parrot_remote::RemoteError::AdminRejected {
                operation: "status",
                code: parrot_remote::admin_v2::v2_err::COMPONENT_NOT_FOUND,
                ..
            }
        ),
        "{err}"
    );
    unauthorized.shutdown().await.unwrap();
    client.shutdown().await.unwrap();
    stop_node(&mut replacement, "replacement source").await;
    stop_node(&mut child, "target").await;
}

async fn start_node(
    temp: &Temp,
    node: &str,
    scheme: &str,
    seed: Option<&NodeAddr>,
) -> (tokio::process::Child, NodeAddr) {
    start_node_with_admins(temp, node, scheme, seed, "operator.test,deploy.test").await
}

async fn start_node_with_admins(
    temp: &Temp,
    node: &str,
    scheme: &str,
    seed: Option<&NodeAddr>,
    admins: &str,
) -> (tokio::process::Child, NodeAddr) {
    start_node_binary(
        temp,
        node,
        scheme,
        seed,
        admins,
        std::path::Path::new(env!("CARGO_BIN_EXE_parrot-node")),
    )
    .await
}

async fn start_node_binary(
    temp: &Temp,
    node: &str,
    scheme: &str,
    seed: Option<&NodeAddr>,
    admins: &str,
    binary: &std::path::Path,
) -> (tokio::process::Child, NodeAddr) {
    let policy = temp.0.join("node-acl.toml");
    std::fs::write(
        &policy,
        r#"
[remote.security.actor_acl]
"/user/counter" = ["operator.test", "second-node.test", "wasm-node.test", "offline.test"]
"/user/next-service" = ["second-node.test"]
"/user/drain-target" = ["operator.test", "second-node.test"]
"/wiring/reader/count" = ["ordinary.test"]
"/wiring/counter/reverse" = ["ordinary.test"]
"/wiring/reader/second" = ["ordinary.test"]
"/wiring/reader/manual" = ["ordinary.test"]
"/wiring/drain-source/count" = ["ordinary.test"]
"/user/reader" = ["operator.test", "wasm-node.test"]
"/user/wasm-service-2026-0" = ["operator.test"]
"/user/wasm-service-2026-1" = ["operator.test", "ordinary.test"]
"#,
    )
    .unwrap();
    let mut command = tokio::process::Command::new(binary);
    for (key, _) in
        std::env::vars_os().filter(|(key, _)| key.to_string_lossy().starts_with("PARROT_"))
    {
        command.env_remove(key);
    }
    let receipt_dir = temp.0.join(format!("{node}.mirror-receipts"));
    if receipt_dir.is_dir() {
        command.env("PARROT_MIRROR_RECEIPT_DIR", receipt_dir);
    }
    if let Some(seed) = seed {
        command.env(
            "PARROT_SEEDS",
            format!("{}://{}@{}", seed.scheme, seed.node_id, seed.addr),
        );
    }
    let mut child = command
        .current_dir(&temp.0)
        .env("PARROT_CONFIG", policy)
        .env("PARROT_NODE_ID", node)
        .env("PARROT_BIND", "127.0.0.1:0")
        .env("PARROT_ACTORS", "")
        .env("PARROT_SCHEME", scheme)
        .env("PARROT_SECURITY_MODE", "mtls")
        .env("PARROT_WASM_EPOCH_TICKS", "1000")
        .env("PARROT_ADMIN_NODES", admins)
        .env("PARROT_TLS_CERT", temp.0.join(format!("{node}.crt")))
        .env("PARROT_TLS_KEY", temp.0.join(format!("{node}.key")))
        .env("PARROT_TLS_CA", temp.0.join("ca.pem"))
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut reader = tokio::io::BufReader::new(child.stdout.take().unwrap().take(65536));
    let endpoint = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let mut line = String::new();
            assert!(
                reader.read_line(&mut line).await.unwrap() > 0,
                "node exited before readiness"
            );
            if let Some(address) = line.strip_prefix("PARROT_NODE_READY=") {
                break address.trim().to_string();
            }
        }
    })
    .await
    .unwrap();
    let address = NodeAddr {
        node_id: node.into(),
        identity_is_explicit: true,
        scheme: scheme.into(),
        addr: endpoint.parse().unwrap(),
    };
    (child, address)
}

async fn exercise_admin(client: &Arc<RemoteActorSystem>, unauthorized: &Arc<RemoteActorSystem>) {
    let component = component();
    assert!(unauthorized
        .deploy_component("wasm-node.test", component.clone())
        .await
        .is_err());
    assert!(client
        .component_status("wasm-node.test", "/user/wasm-service-2026")
        .await
        .is_err());
    let mut bad = component.clone();
    bad.name = "bad-digest".into();
    if let AdminArtifactRef::Wasm { digest, .. } = &mut bad.artifact {
        *digest = "0".repeat(64);
    }
    let error = client
        .deploy_component("wasm-node.test", bad)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("digest"), "{error}");
    let paths = client
        .deploy_component("wasm-node.test", component.clone())
        .await
        .unwrap();
    assert_eq!(
        paths,
        ["/user/wasm-service-2026-0", "/user/wasm-service-2026-1"]
    );
    let peer = client.component_peer("wasm-node.test").unwrap();
    let pool_member = peer
        .resolve_instance(component.clone(), &paths[1])
        .await
        .unwrap();
    assert_eq!(pool_member.path, paths[1]);
    assert!(unauthorized
        .component_peer("wasm-node.test")
        .unwrap()
        .resolve_instance(component.clone(), &paths[1])
        .await
        .is_err());
    let actor = pool_member.connect(unauthorized).unwrap();
    let response = actor
        .ask(
            Box::new(WasmAsk {
                type_key: "echo".into(),
                payload: b"authorized pool member".to_vec(),
            }),
            Duration::from_secs(3),
        )
        .await
        .unwrap()
        .downcast::<parrot_node::WasmReply>()
        .unwrap();
    assert_eq!(response.0, b"authorized pool member");
    assert!(peer
        .resolve_instance(component.clone(), "/user/wasm-service-2026")
        .await
        .is_err());
    let mut mismatch = component.clone();
    mismatch.config = None;
    assert!(matches!(
        peer.resolve_instance(mismatch, &paths[1]).await,
        Err(parrot_remote::RemoteError::AdminRejected {
            code: parrot_remote::admin_v2::v2_err::COMPONENT_CHANGED,
            ..
        })
    ));
    let actor: BoxedActorRef = Box::new(
        client
            .remote_ref(&format!("parrot://wasm-node.test{}", paths[0]))
            .unwrap(),
    );
    assert_eq!(ask(&actor, "started", &[]).await, [1]);
    assert_eq!(ask(&actor, "config", b"label").await, "远端配置".as_bytes());
    let nested = String::from_utf8(ask(&actor, "config", b"nested").await).unwrap();
    let table: toml::Table = toml::from_str(&format!("value = {nested}")).unwrap();
    assert_eq!(table["value"]["limit"].as_integer(), Some(7));
    actor
        .tell(WasmTell {
            type_key: "bump".into(),
            payload: vec![9],
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while ask(&actor, "counter", &[]).await != 9u64.to_le_bytes() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        client
            .deploy_component("wasm-node.test", component.clone())
            .await
            .unwrap(),
        paths
    );
    assert_eq!(ask(&actor, "counter", &[]).await, 9u64.to_le_bytes());
    let states = client
        .component_status("wasm-node.test", "/user/wasm-service-2026")
        .await
        .unwrap();
    assert_eq!(states.len(), 2);
    assert!(states
        .iter()
        .all(|state| state.version == "2.3.4" && state.state == "running"));
    let mut neighbor = component.clone();
    neighbor.name = "wasm-service-2026-side".into();
    neighbor.instances = AdminInstancePolicy::Singleton;
    client
        .deploy_component("wasm-node.test", neighbor)
        .await
        .unwrap();
    assert_eq!(
        client
            .drain_component(
                "wasm-node.test",
                "/user/wasm-service-2026",
                Duration::from_secs(5)
            )
            .await
            .unwrap(),
        (2, 0)
    );
    assert!(client
        .component_status("wasm-node.test", "/user/wasm-service-2026")
        .await
        .is_err());
    assert_eq!(
        client
            .component_status("wasm-node.test", "/user/wasm-service-2026-side")
            .await
            .unwrap()
            .len(),
        1
    );
    client
        .stop_component("wasm-node.test", "/user/wasm-service-2026-side")
        .await
        .unwrap();
    // A fresh generation can be deployed after the owned instances retire.
    client
        .deploy_component("wasm-node.test", component)
        .await
        .unwrap();
    assert_eq!(ask(&actor, "counter", &[]).await, 0u64.to_le_bytes());
    client
        .stop_component("wasm-node.test", "/user/wasm-service-2026")
        .await
        .unwrap();
}

async fn stop_node(child: &mut tokio::process::Child, name: &str) {
    #[cfg(unix)]
    {
        assert!(tokio::process::Command::new("kill")
            .args(["-TERM", &child.id().unwrap().to_string()])
            .status()
            .await
            .unwrap()
            .success());
        let status = tokio::time::timeout(Duration::from_secs(15), child.wait())
            .await
            .unwrap_or_else(|_| panic!("Node shutdown timed out: {name}"))
            .unwrap();
        assert!(status.success(), "{name}: {status}");
    }
    #[cfg(not(unix))]
    {
        child
            .kill()
            .await
            .unwrap_or_else(|error| panic!("stop {name}: {error}"));
        child.wait().await.unwrap();
    }
}

async fn reconcile_placement(
    client: &Arc<RemoteActorSystem>,
    unauthorized: &Arc<RemoteActorSystem>,
    temp: &Temp,
    addresses: [&NodeAddr; 2],
) {
    use parrot_app::{
        orchestrator::{AppSupervisor, MemStateStore, ObservedNode, ReconcileAction, SystemClock},
        AppManifest, EngineKind,
    };
    use std::collections::BTreeMap;
    let AdminArtifactRef::Wasm { digest, uri } = component().artifact else {
        unreachable!()
    };
    let manifest = AppManifest::from_toml(&format!(
        r#"
name = "placed"
version = "1.0.0"
[[components]]
name = "counter"
engine = "parrot"
placement = {{ role = "primary" }}
artifact = {{ Wasm = {{ digest = "{digest}", uri = "{uri}" }} }}
[[components]]
name = "reader"
engine = "parrot"
deps = ["counter"]
placement = {{ role = "secondary" }}
artifact = {{ Wasm = {{ digest = "{digest}", uri = "{uri}" }} }}
"#
    ))
    .unwrap();
    let inventory: BTreeMap<_, _> = [
        ("wasm-node.test", "primary"),
        ("second-node.test", "secondary"),
    ]
    .into_iter()
    .map(|(node, role)| {
        (
            node.to_string(),
            ObservedNode {
                engine: EngineKind::Parrot,
                role: role.into(),
                realm: String::new(),
                labels: vec![],
            },
        )
    })
    .collect();
    let mut supervisor = AppSupervisor::new(
        manifest.clone(),
        Arc::new(MemStateStore::default()),
        Arc::new(SystemClock),
    )
    .unwrap();
    let denied = supervisor
        .reconcile_remote_components(unauthorized, &inventory)
        .await
        .unwrap_err();
    assert!(denied.contains("status"), "{denied}");
    let mut incomplete = inventory.clone();
    incomplete.insert("absent.test".into(), inventory["second-node.test"].clone());
    let offline = supervisor
        .reconcile_remote_components(client, &incomplete)
        .await
        .unwrap_err();
    assert!(offline.contains("absent.test"), "{offline}");
    let first = supervisor
        .reconcile_remote_components(client, &inventory)
        .await
        .unwrap();
    assert!(
        matches!(&first.actions[..], [ReconcileAction::Deploy{comp,node},ReconcileAction::Wait{comp:waiting,..}] if comp=="counter" && node=="wasm-node.test" && waiting=="reader")
    );
    let counter: BoxedActorRef = Box::new(
        client
            .remote_ref("parrot://wasm-node.test/user/counter")
            .unwrap(),
    );
    counter
        .ask(WasmTell {
            type_key: "bump".into(),
            payload: vec![9],
        })
        .await
        .unwrap();
    let second = supervisor
        .reconcile_remote_components(client, &inventory)
        .await
        .unwrap();
    assert!(
        matches!(&second.actions[..], [ReconcileAction::Deploy{comp,node}] if comp=="reader" && node=="second-node.test")
    );
    assert!(
        supervisor
            .reconcile_remote_components(client, &inventory)
            .await
            .unwrap()
            .converged
    );
    let reader: BoxedActorRef = Box::new(
        client
            .remote_ref("parrot://second-node.test/user/reader")
            .unwrap(),
    );
    assert_eq!(ask(&reader, "echo", b"placed").await, b"placed");
    assert_eq!(ask(&counter, "counter", &[]).await, 9u64.to_le_bytes());
    // An equal version and path cannot vouch for different desired configuration.
    let mut changed = manifest.clone();
    changed.components[0].config = Some(toml::from_str("different = true").unwrap());
    let mut other = AppSupervisor::new(
        changed,
        Arc::new(MemStateStore::default()),
        Arc::new(SystemClock),
    )
    .unwrap();
    assert!(other
        .reconcile_remote_components(client, &inventory)
        .await
        .is_err());
    assert_eq!(ask(&counter, "counter", &[]).await, 9u64.to_le_bytes());
    let mut newer = manifest.clone();
    newer.version = "2.0.0".into();
    let mut upgrading = AppSupervisor::new(
        newer,
        Arc::new(MemStateStore::default()),
        Arc::new(SystemClock),
    )
    .unwrap();
    let deferred = upgrading
        .reconcile_remote_components(client, &inventory)
        .await
        .unwrap();
    assert!(!deferred.converged);
    assert!(
        matches!(&deferred.actions[..], [ReconcileAction::Wait {comp, reason}, ReconcileAction::Wait {comp: dep, ..}] if comp == "counter" && reason.contains("retirement") && dep == "reader")
    );
    let duplicate = supervisor.deploy_payload(&manifest.components[0]).unwrap();
    client
        .deploy_component("second-node.test", duplicate)
        .await
        .unwrap();
    let ambiguous = supervisor
        .reconcile_remote_components(client, &inventory)
        .await
        .unwrap_err();
    assert!(
        ambiguous.contains("counter has instances on multiple inventory nodes"),
        "{ambiguous}"
    );
    assert_eq!(ask(&counter, "counter", &[]).await, 9u64.to_le_bytes());
    client
        .stop_component("second-node.test", "/user/counter")
        .await
        .unwrap();
    client
        .stop_component("wasm-node.test", "/user/counter")
        .await
        .unwrap();
    client
        .stop_component("second-node.test", "/user/reader")
        .await
        .unwrap();
    let manifest_path = temp.0.join("application.toml");
    let config_path = temp.0.join("controller.toml");
    let inventory_path = temp.0.join("placement.toml");
    std::fs::write(&manifest_path, manifest.to_toml().unwrap()).unwrap();
    std::fs::write(&inventory_path, toml::to_string(&inventory).unwrap()).unwrap();
    let seeds = addresses.map(|addr| format!("{}://{}@{}", addr.scheme, addr.node_id, addr.addr));
    std::fs::write(
        &config_path,
        format!(
            r#"
[remote.node]
node_id = "deploy.test"
scheme = "{}"
bind = "127.0.0.1:0"
seeds = {seeds:?}
[remote.security]
mode = "mtls"
cert_path = "{}"
key_path = "{}"
ca_path = "{}"
"#,
            addresses[0].scheme,
            temp.0.join("deploy.test.crt").display(),
            temp.0.join("deploy.test.key").display(),
            temp.0.join("ca.pem").display()
        ),
    )
    .unwrap();
    let args = [
        "deploy".into(),
        "--config".into(),
        config_path.into_os_string(),
        "--inventory".into(),
        inventory_path.into_os_string(),
        "--manifest".into(),
        manifest_path.clone().into_os_string(),
    ];
    #[cfg(unix)]
    activation::exercise(&args, &temp.0, &manifest, client, unauthorized).await;
    manifest_wiring::exercise(
        &args,
        &manifest_path,
        &manifest,
        &inventory,
        client,
        unauthorized,
    )
    .await;
    parrot_app::cli::execute(args.clone()).await.unwrap();
    assert_eq!(ask(&reader, "echo", b"cli").await, b"cli");
    counter
        .ask(WasmTell {
            type_key: "bump".into(),
            payload: vec![7],
        })
        .await
        .unwrap();
    parrot_app::cli::execute(args.clone()).await.unwrap();
    assert_eq!(ask(&counter, "counter", &[]).await, 7u64.to_le_bytes());
    let peer = client.component_peer("wasm-node.test").unwrap();
    let stale = peer
        .prepare_retirement(supervisor.deploy_payload(&manifest.components[0]).unwrap())
        .await
        .unwrap()
        .unwrap();
    staging::exercise(&args, &temp.0, &supervisor, client, unauthorized).await;
    let deadline = Duration::from_secs(3);
    let address = peer
        .resolve_instance(
            supervisor.deploy_payload(&manifest.components[0]).unwrap(),
            "/user/counter",
        )
        .await
        .unwrap();
    let old_instance = address.connect(client).unwrap();
    let read = || {
        Box::new(WasmAsk {
            type_key: "counter".into(),
            payload: vec![],
        }) as parrot_api::types::BoxedMessage
    };
    let bump = || {
        Box::new(WasmTell {
            type_key: "bump".into(),
            payload: vec![4],
        }) as parrot_api::types::BoxedMessage
    };
    let denied = address.connect(unauthorized).unwrap();
    let denied_result = denied.tell(bump(), deadline).await.unwrap_err();
    assert!(
        denied_result.to_string().contains("actor access denied"),
        "{denied_result}"
    );
    let value = old_instance
        .ask(read(), deadline)
        .await
        .unwrap()
        .downcast::<parrot_node::WasmReply>()
        .unwrap();
    assert_eq!(value.0, 7u64.to_le_bytes());
    // The reverse dependency walk sees reader first. A later mismatch on counter
    // must fail preflight before reader or any other component is stopped.
    assert!(other
        .retire_remote_components(client, &inventory, Duration::from_secs(5))
        .await
        .is_err());
    assert_eq!(ask(&reader, "echo", b"still here").await, b"still here");
    assert_eq!(ask(&counter, "counter", &[]).await, 7u64.to_le_bytes());
    let mut retire = args.clone();
    retire[0] = "retire".into();
    parrot_app::cli::execute(retire.clone()).await.unwrap();
    assert!(counter
        .ask(WasmAsk {
            type_key: "counter".into(),
            payload: vec![]
        })
        .await
        .is_err());
    assert!(reader
        .ask(WasmAsk {
            type_key: "echo".into(),
            payload: vec![]
        })
        .await
        .is_err());
    parrot_app::cli::execute(retire).await.unwrap();
    parrot_app::cli::execute(args).await.unwrap();
    let stale_result = stale.retire(Duration::from_secs(5)).await;
    assert!(
        matches!(
            stale_result,
            Err(parrot_remote::RemoteError::AdminRejected {
                operation: "retire",
                code: parrot_remote::admin_v2::v2_err::COMPONENT_CHANGED,
                ..
            })
        ),
        "stale receipt affected replacement: {stale_result:?}"
    );
    assert_eq!(ask(&counter, "counter", &[]).await, 0u64.to_le_bytes());
    assert!(
        old_instance.ask(read(), deadline).await.is_err(),
        "stale ASK reached the replacement"
    );
    assert!(
        old_instance.tell(bump(), deadline).await.is_err(),
        "stale TELL reached the replacement"
    );
    assert_eq!(ask(&counter, "counter", &[]).await, 0u64.to_le_bytes());
    let fresh = peer
        .resolve_instance(
            supervisor.deploy_payload(&manifest.components[0]).unwrap(),
            "/user/counter",
        )
        .await
        .unwrap();
    assert_ne!(address.generation, fresh.generation);
    let fresh = fresh.connect(client).unwrap();
    fresh.tell(bump(), deadline).await.unwrap();
    let value = fresh
        .ask(read(), deadline)
        .await
        .unwrap()
        .downcast::<parrot_node::WasmReply>()
        .unwrap();
    assert_eq!(value.0, 4u64.to_le_bytes());
    exercise_component_wire(
        client,
        unauthorized,
        supervisor.deploy_payload(&manifest.components[1]).unwrap(),
        supervisor.deploy_payload(&manifest.components[0]).unwrap(),
    )
    .await;
}

async fn exercise_component_wire(
    controller: &Arc<RemoteActorSystem>,
    business: &Arc<RemoteActorSystem>,
    reader: ComponentDeploy,
    counter: ComponentDeploy,
) {
    use parrot_remote::component_instance::{ComponentInstance, ComponentWire};
    let deadline = Duration::from_secs(3);
    let source = controller.component_peer("second-node.test").unwrap();
    let destination = controller.component_peer("wasm-node.test").unwrap();
    let local_target = destination
        .resolve_wire_target(counter.clone(), "/user/counter", "wasm-node.test")
        .await
        .expect("a locally authorized source can resolve its target generation");
    let denied = source
        .resolve_wire_target(reader.clone(), "/user/reader", "second-node.test")
        .await;
    assert!(
        matches!(denied, Err(parrot_remote::RemoteError::AdminRejected { code, .. })
        if code == parrot_remote::ErrCode::Forbidden as u16),
        "{denied:?}"
    );
    let unavailable = destination
        .resolve_wire_target(counter.clone(), "/user/counter", "offline.test")
        .await;
    assert!(
        matches!(&unavailable, Err(parrot_remote::RemoteError::AdminRejected { detail, .. })
        if detail.contains("direct mTLS source connection")),
        "{unavailable:?}"
    );
    let mut wire = ComponentWire {
        source: source
            .resolve_instance(reader.clone(), "/user/reader")
            .await
            .unwrap(),
        alias: "/user/count".into(),
        target: destination
            .resolve_instance(counter.clone(), "/user/counter")
            .await
            .unwrap(),
    };
    assert_eq!(local_target, wire.target);
    let denied_local = source
        .bind_wire(ComponentWire {
            target: wire.source.clone(),
            ..wire.clone()
        })
        .await;
    assert!(
        matches!(&denied_local, Err(parrot_remote::RemoteError::AdminRejected { detail, .. })
        if detail.contains("target actor ACL denies the source node")),
        "{denied_local:?}"
    );
    let read = || {
        Box::new(WasmAsk {
            type_key: "counter".into(),
            payload: vec![],
        }) as parrot_api::types::BoxedMessage
    };
    let bump = || {
        Box::new(WasmTell {
            type_key: "bump".into(),
            payload: vec![3],
        }) as parrot_api::types::BoxedMessage
    };
    async fn value(reference: &ComponentInstance) -> u64 {
        let reply = reference
            .ask(
                Box::new(WasmAsk {
                    type_key: "counter".into(),
                    payload: vec![],
                }),
                Duration::from_secs(3),
            )
            .await
            .unwrap()
            .downcast::<parrot_node::WasmReply>()
            .unwrap();
        u64::from_le_bytes(reply.0.try_into().unwrap())
    }
    let direct = wire.target.connect(business).unwrap();
    assert!(direct
        .ask(read(), deadline)
        .await
        .unwrap_err()
        .to_string()
        .contains("actor access denied"));
    let denied = business
        .component_peer("second-node.test")
        .unwrap()
        .bind_wire(wire.clone())
        .await;
    assert!(denied.is_err());
    let mut ungranted = wire.clone();
    ungranted.alias = "/user/ungranted".into();
    assert!(
        matches!(source.bind_wire(ungranted).await, Err(parrot_remote::RemoteError::AdminRejected { detail, .. }) if detail.contains("explicit actor ACL grant"))
    );
    let address = source.bind_wire(wire.clone()).await.unwrap();
    assert_eq!(address, source.bind_wire(wire.clone()).await.unwrap());
    let old = address.connect(business).unwrap();
    assert!(address
        .connect(controller)
        .unwrap()
        .ask(read(), deadline)
        .await
        .unwrap_err()
        .to_string()
        .contains("actor access denied"));
    assert_eq!(value(&old).await, 4);
    old.tell(bump(), deadline).await.unwrap();
    assert_eq!(value(&old).await, 7);

    destination
        .prepare_retirement(counter.clone())
        .await
        .unwrap()
        .unwrap()
        .retire(deadline)
        .await
        .unwrap();
    destination.deploy(counter.clone()).await.unwrap();
    assert!(matches!(
        old.tell(bump(), deadline).await,
        Err(parrot_api::errors::ActorError::ActorNotFound(_))
    ));
    wire.target = destination
        .resolve_instance(counter, "/user/counter")
        .await
        .unwrap();
    let rebound = source.bind_wire(wire.clone()).await.unwrap();
    assert_ne!(address.generation, rebound.generation);
    let current = rebound.connect(business).unwrap();
    assert_eq!(value(&current).await, 0);
    assert!(matches!(
        old.ask(read(), deadline).await,
        Err(parrot_api::errors::ActorError::ActorNotFound(_))
    ));
    current.tell(bump(), deadline).await.unwrap();
    assert_eq!(value(&current).await, 3);

    source
        .prepare_retirement(reader.clone())
        .await
        .unwrap()
        .unwrap()
        .retire(deadline)
        .await
        .unwrap();
    source.deploy(reader.clone()).await.unwrap();
    assert!(matches!(
        source.bind_wire(wire.clone()).await,
        Err(parrot_remote::RemoteError::AdminRejected {
            code: parrot_remote::admin_v2::v2_err::COMPONENT_CHANGED,
            ..
        })
    ));
    assert!(matches!(
        current.tell(bump(), deadline).await,
        Err(parrot_api::errors::ActorError::ActorNotFound(_))
    ));
    wire.source = source
        .resolve_instance(reader, "/user/reader")
        .await
        .unwrap();
    let fresh = source
        .bind_wire(wire)
        .await
        .unwrap()
        .connect(business)
        .unwrap();
    assert_eq!(value(&fresh).await, 3);
    fresh.tell(bump(), deadline).await.unwrap();
    assert_eq!(value(&fresh).await, 6);
    // Stop only the underlying actor. Its deployment record and wire still
    // exist, so generation equality alone cannot fence a dead source.
    use parrot_api::address::ActorRef as _;
    controller
        .remote_ref("parrot://second-node.test/user/reader")
        .unwrap()
        .stop()
        .await
        .unwrap();
    tokio::time::timeout(deadline, async {
        loop {
            let states = source.status("/user/reader").await.unwrap();
            if matches!(states.as_slice(), [s] if s.state == "unavailable") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert!(matches!(
        fresh.tell(bump(), deadline).await,
        Err(parrot_api::errors::ActorError::ActorNotFound(_))
    ));
}

#[tokio::test]
async fn mtls_tcp_node_admin_deploys_real_wasm_and_preserves_component_ownership() {
    authenticated_process("tcp").await;
}

#[cfg(unix)]
async fn exercise_wire_drain(
    controller: &Arc<RemoteActorSystem>,
    business: &Arc<RemoteActorSystem>,
    target_pid: u32,
    policy: AdminInstancePolicy,
) {
    use parrot_remote::component_instance::ComponentWire;
    async fn signal(pid: u32, action: &str) {
        assert!(tokio::process::Command::new("kill")
            .args([action, &pid.to_string()])
            .status()
            .await
            .unwrap()
            .success());
    }
    let source = controller.component_peer("second-node.test").unwrap();
    let target = controller.component_peer("wasm-node.test").unwrap();
    let mut spec = component();
    spec.instances = policy;
    spec.name = "drain-source".into();
    source.deploy(spec.clone()).await.unwrap();
    let source_address = source.resolve_wiring_source(spec.clone()).await.unwrap();
    // A new destination gives an independent business counter for this retirement.
    let mut destination = spec.clone();
    destination.instances = AdminInstancePolicy::Singleton;
    destination.name = "drain-target".into();
    target.deploy(destination.clone()).await.unwrap();
    let target_address = target
        .resolve_instance(destination, "/user/drain-target")
        .await
        .unwrap();
    let address = if matches!(policy, AdminInstancePolicy::Singleton) {
        source
            .bind_wire(ComponentWire {
                source: source_address,
                target: target_address.clone(),
                alias: "/user/count".into(),
            })
            .await
            .unwrap()
    } else {
        source
            .reconcile_wiring(parrot_remote::component_instance::ComponentWiring {
                source: source_address,
                aliases: [("/user/count".into(), target_address.clone())].into(),
            })
            .await
            .unwrap()
            .remove("/user/count")
            .unwrap()
    };
    let wire = address.connect(business).unwrap();
    let read = || {
        Box::new(WasmAsk {
            type_key: "counter".into(),
            payload: vec![],
        }) as parrot_api::types::BoxedMessage
    };
    let add = || {
        Box::new(WasmTell {
            type_key: "bump".into(),
            payload: vec![13],
        }) as parrot_api::types::BoxedMessage
    };
    let wait = Duration::from_secs(12);
    signal(target_pid, "-STOP").await;
    // The source's five-second second-hop deadline expires while its target is
    // paused. Both tracking slots must still belong to the original instance.
    let (ask, tell) = tokio::join!(wire.ask(read(), wait), wire.tell(add(), wait));
    let busy = if matches!(policy, AdminInstancePolicy::Singleton) {
        1
    } else {
        // Two admissions rotate through members 0 and 1. The idle member can
        // retire while the target is suspended and the other two own receipts.
        assert_eq!(
            controller
                .drain_component(
                    "second-node.test",
                    "/user/drain-source-2",
                    Duration::from_secs(2)
                )
                .await
                .unwrap(),
            (1, 0)
        );
        for path in ["/user/drain-source-0", "/user/drain-source-1"] {
            assert_eq!(
                controller
                    .drain_component("second-node.test", path, Duration::from_millis(200))
                    .await
                    .unwrap(),
                (0, 1)
            );
        }
        2
    };
    let retirement = source.prepare_retirement(spec).await.unwrap().unwrap();
    let retire = retirement.retire(Duration::from_millis(200)).await;
    let states = source.status("/user/drain-source").await.unwrap();
    let rejected = wire.tell(add(), Duration::from_secs(2)).await;
    signal(target_pid, "-CONT").await;
    assert!(
        states.len() == busy && states.iter().all(|s| s.state == "draining"),
        "{states:?}"
    );
    let ask = ask.unwrap_err().to_string();
    let tell = tell.unwrap_err().to_string();
    assert!(
        ask.contains("remote ask") && ask.contains("/user/drain-target"),
        "{ask}"
    );
    assert!(
        tell.contains("completion TELL") && tell.contains("/user/drain-target"),
        "{tell}"
    );
    assert!(retire
        .unwrap_err()
        .to_string()
        .contains(&format!("drained 0, aborted {busy}")));
    assert!(
        matches!(
            rejected,
            Err(parrot_api::errors::ActorError::ActorNotFound(_))
        ),
        "{rejected:?}"
    );
    assert_eq!(
        retirement.retire(Duration::from_secs(5)).await.unwrap() as usize,
        busy
    );
    let value = target_address
        .connect(controller)
        .unwrap()
        .ask(read(), wait)
        .await
        .unwrap()
        .downcast::<parrot_node::WasmReply>()
        .unwrap();
    assert_eq!(value.0, 13u64.to_le_bytes());
    controller
        .stop_component("wasm-node.test", "/user/drain-target")
        .await
        .unwrap();
}
#[tokio::test]
async fn mtls_quic_node_admin_deploys_real_wasm_and_preserves_component_ownership() {
    authenticated_process("quic").await;
}
