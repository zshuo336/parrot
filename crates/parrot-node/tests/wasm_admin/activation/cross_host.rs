// SPDX-License-Identifier: AGPL-3.0-only
use super::*;

// The companion harness starts the native node on a second physical host.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires scripts/check_release_routes_cross_host.py and a second host"]
async fn fixed_entry_switches_between_physical_hosts() {
    let exchange = PathBuf::from(std::env::var_os("PARROT_NATIVE_PEER_EXCHANGE").unwrap());
    assert!(std::env::var_os("PARROT_TEST_APP_BINARY").is_some());
    let temp = Temp::new();
    let issue = issue_credentials(&temp);
    issue("wasm-node.test");
    issue("second-node.test");
    issue("deploy.test");
    let ordinary = issue("ordinary.test");
    for file in ["ca.pem", "wasm-node.test.crt", "wasm-node.test.key"] {
        std::fs::copy(temp.0.join(file), exchange.join(file)).unwrap();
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
    let native = NodeAddr {
        node_id: "wasm-node.test".into(),
        identity_is_explicit: true,
        scheme: "tcp".into(),
        addr: ([127, 0, 0, 1], port).into(),
    };
    let (mut node, entry) = start_node(&temp, "second-node.test", "tcp", Some(&native)).await;
    let business = RemoteActorSystem::new(
        RemoteConfig::tcp("ordinary.test", Some("127.0.0.1:0".parse().unwrap()))
            .with_mtls(ordinary, []),
        Arc::new(Empty),
    )
    .unwrap();
    business.start().await.unwrap();
    business.connect(&entry).await.unwrap();
    let dir = &temp.0;
    let AdminArtifactRef::Wasm { digest, uri } = component().artifact else {
        unreachable!()
    };
    let manifest = AppManifest::from_toml(&format!(
        r#"
name = "physical"
version = "2.0.0"
[[components]]
name = "counter"
engine = "parrot"
placement = {{ role = "primary" }}
artifact = {{ Wasm = {{ digest = "{digest}", uri = "{uri}" }} }}
[[components]]
name = "reader"
engine = "parrot"
placement = {{ role = "primary" }}
artifact = {{ Wasm = {{ digest = "{digest}", uri = "{uri}" }} }}
[[wiring]]
from = "reader:/user/count"
to = "counter:/user/counter"
qos = "lan"
[[wiring]]
from = "reader:/user/second"
to = "counter:/user/counter"
qos = "lan"
"#
    ))
    .unwrap();
    std::fs::write(dir.join("active.toml"), manifest.to_toml().unwrap()).unwrap();
    std::fs::write(dir.join("inventory.toml"),
        "[\"second-node.test\"]\nengine='parrot'\nrole='primary'\nrealm=''\nlabels=[]\n[\"wasm-node.test\"]\nengine='parrot'\nrole='secondary'\nrealm=''\nlabels=[]\n").unwrap();
    std::fs::write(
        dir.join("controller.toml"),
        format!(
            r#"
[remote.node]
node_id = "deploy.test"
scheme = "tcp"
bind = "127.0.0.1:0"
seeds = ["tcp://second-node.test@{}", "tcp://wasm-node.test@{}"]
[remote.security]
mode = "mtls"
cert_path = "{}"
key_path = "{}"
ca_path = "{}"
"#,
            entry.addr,
            native.addr,
            dir.join("deploy.test.crt").display(),
            dir.join("deploy.test.key").display(),
            dir.join("ca.pem").display()
        ),
    )
    .unwrap();
    std::fs::create_dir(dir.join("journal")).unwrap();
    let mut args: Vec<OsString> = vec![
        "stage".into(),
        "--config".into(),
        dir.join("controller.toml").into(),
        "--inventory".into(),
        dir.join("inventory.toml").into(),
        "--manifest".into(),
        dir.join("active.toml").into(),
        "--journal".into(),
        dir.join("journal").into(),
    ];
    deploy(&args).await.unwrap();
    args[0] = "activate".into();
    let entries = manifest_wiring::deploy_receipt(&args, "entrypoints ")
        .await
        .unwrap()
        .unwrap();
    let logic = entries["reader:/user/second"].connect(&business).unwrap();
    let state = entries["reader:/user/count"].connect(&business).unwrap();
    assert_eq!(
        call(&logic, "up", &7u64.to_le_bytes()).await.unwrap(),
        8u64.to_le_bytes()
    );
    state
        .tell(
            Box::new(WasmTell {
                type_key: "bump".into(),
                payload: vec![17],
            }),
            DEADLINE,
        )
        .await
        .unwrap();
    assert_eq!(
        call(&state, "counter", &[]).await.unwrap(),
        17u64.to_le_bytes()
    );
    release_routes(&args, &manifest, &logic, &state, 17, &business).await;
    args[0] = "retire".into();
    deploy(&args).await.unwrap();
    business.shutdown().await.unwrap();
    stop_node(&mut node, "fixed entry").await;
}
