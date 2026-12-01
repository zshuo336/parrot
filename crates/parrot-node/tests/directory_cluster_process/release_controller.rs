// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_remote::component_instance::ComponentAddress;
use serde_json::Value;
use std::{collections::BTreeMap, fs, os::unix::process::ExitStatusExt, process::Output};

const RESOURCE: &str = "/singletons/release-orders";
const AUDITOR: &str = "election-reader.test";
const CONTROLLERS: [&str; 2] = ["controller-a.test", "controller-b.test"];
const WORKERS: [&str; 2] = ["alpha.test", "beta.test"];

fn security(root: &Path, name: &str) -> String {
    format!(
        "[remote.security]\nmode='mtls'\ncert_path={:?}\nkey_path={:?}\nca_path={:?}\n",
        root.join(format!("{name}.pem")),
        root.join(format!("{name}.key")),
        root.join("ca.pem")
    )
}

async fn record(directory: &OwnershipClusterClient) -> (u64, Value) {
    let status = directory
        .read_value(RESOURCE, Duration::from_secs(10))
        .await
        .unwrap();
    let OwnershipStatus::Applied {
        outcome: OwnershipOutcome::ValueObserved {
            value: Some(value), ..
        },
        ..
    } = status
    else {
        panic!("missing release register: {status:?}")
    };
    (
        value.revision,
        serde_json::from_slice(&value.value).unwrap(),
    )
}

async fn invoke(mut command: Command, expected_error: Option<&str>) -> Output {
    let output = tokio::time::timeout(Duration::from_secs(80), command.output())
        .await
        .expect("release CLI deadline")
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    if let Some(error) = expected_error {
        assert!(
            !output.status.success() && stderr.contains(error),
            "{output:?}"
        );
    } else {
        assert!(output.status.success(), "{stderr}");
    }
    output
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a separately built PARROT_TEST_APP_BINARY with parrot-app/host"]
async fn second_controller_finishes_partially_published_release_from_quorum() {
    let binary = std::env::var_os("PARROT_TEST_APP_BINARY").expect("release CLI");
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let (voters, mut children, remote, directory) =
        singleton::directory_fixture(root, &CONTROLLERS, &WORKERS).await;
    let mut ports = cluster::reserve_ports(2);
    let addresses: Vec<_> = WORKERS
        .iter()
        .zip(&ports)
        .map(|(name, port)| NodeAddr::tcp(*name, port.as_ref().unwrap().local_addr().unwrap()))
        .collect();
    let routes: Vec<_> = addresses
        .iter()
        .map(|a| format!("tcp://{}@{}", a.node_id, a.addr))
        .collect();
    let wasm = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../parrot-wasm/tests/fixtures/fixture-component.wasm")
        .canonicalize()
        .unwrap();
    let uri = url::Url::from_file_path(wasm).unwrap();
    let mut manifest = String::from("name='orders'\nversion='1.0.0'\n");
    let mut inventory = String::new();
    for (i, component) in ["alpha", "beta"].iter().enumerate() {
        let name = WORKERS[i];
        let other = ["beta", "alpha"][i];
        let seeds = &routes[..i];
        let admins = [CONTROLLERS[0], CONTROLLERS[1], AUDITOR];
        let policy = format!(
            "[remote.node]\nnode_id={name:?}\nbind={:?}\nseeds={seeds:?}\n{}admin_nodes={admins:?}\n[remote.security.actor_acl]\n'/user/{component}'=[{AUDITOR:?},{:?}]\n'/wiring/{component}/entry'=[{AUDITOR:?}]\n",
            addresses[i].addr.to_string(), security(root, name), WORKERS[1-i]
        );
        let config = root.join(format!("{name}.toml"));
        fs::write(&config, policy).unwrap();
        drop(ports[i].take());
        let mut worker = launch_command(&config)
            .env("PARROT_ACTORS", "")
            // The assertion exercises routing after takeover across debug and release builds.
            .env("PARROT_WASM_EPOCH_TICKS", "1000")
            .spawn()
            .unwrap();
        ready(&mut worker).await;
        children.push(worker);
        remote.connect(&addresses[i]).await.unwrap();
        inventory.push_str(&format!(
            "[{name:?}]\nengine='parrot'\nrole={component:?}\nrealm=''\nlabels=[]\n"
        ));
        manifest.push_str(&format!("\n[[components]]\nname={component:?}\nengine='parrot'\nplacement={{role={component:?}}}\nartifact={{Wasm={{uri='{uri}',digest='sha256:6d3140b431d842807cb9e3e0ffe34d2e1e1138af946164f3cb350202ac00788e'}}}}\n[[wiring]]\nfrom='{component}:/user/entry'\nto='{other}:/user/{other}'\nqos='lan'\n"));
    }
    for name in CONTROLLERS {
        let work = root.join(name);
        fs::create_dir(&work).unwrap();
        fs::write(work.join("manifest.toml"), &manifest).unwrap();
        fs::write(work.join("inventory.toml"), &inventory).unwrap();
        fs::write(
            work.join("group.toml"),
            format!("name='orders'\ngroup='singleton-process'\nvoters={voters:?}\n"),
        )
        .unwrap();
        fs::write(
            work.join("controller.toml"),
            format!(
                "[remote.node]\nnode_id={name:?}\nbind='127.0.0.1:0'\nseeds={routes:?}\n{}",
                security(root, name)
            ),
        )
        .unwrap();
    }
    let command = |name: &str, action: &str| {
        let mut cmd = Command::new(&binary);
        cmd.current_dir(root.join(name))
            .args([
                action,
                "--config",
                "controller.toml",
                "--inventory",
                "inventory.toml",
                "--manifest",
                "manifest.toml",
                "--directory-journal",
                "group.toml",
            ])
            .kill_on_drop(true);
        cmd
    };
    let [first, next] = CONTROLLERS;
    invoke(command(first, "stage"), None).await;
    let (_, staged) = record(&directory).await;
    assert_eq!(staged["generations"].as_object().unwrap().len(), 2);
    let (_backpressure, output) = blocked_output::full_output();
    let mut original = command(first, "activate").stdout(output).spawn().unwrap();
    let alpha = remote.component_peer(WORKERS[0]).unwrap();
    let beta = remote.component_peer(WORKERS[1]).unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            assert!(
                original.try_wait().unwrap().is_none(),
                "controller exited before publication"
            );
            if alpha.status("/_wiring/managed/alpha").await.is_ok()
                && beta.status("/_wiring/held/beta").await.is_ok()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("partially published release");
    let (revision, pending) = record(&directory).await;
    assert_eq!(
        pending["activation"]["sources"],
        serde_json::json!(["alpha", "beta"])
    );
    let decision: [u8; 16] = serde_json::from_value(pending["activation"]["id"].clone()).unwrap();
    assert_eq!(u64::from_be_bytes(decision[..8].try_into().unwrap()), 1);
    original.kill().await.unwrap();
    assert_eq!(original.wait().await.unwrap().signal(), Some(libc::SIGKILL));
    children[2].kill().await.unwrap(); // elect the successor with only two of three voters available
    invoke(
        command(next, "retire"),
        Some("finish the pending activation"),
    )
    .await;
    assert_eq!(record(&directory).await, (revision, pending.clone()));
    let resumed = invoke(command(next, "activate"), None).await;
    let stdout = String::from_utf8(resumed.stdout).unwrap();
    let entries: BTreeMap<String, ComponentAddress> = serde_json::from_str(
        stdout
            .lines()
            .find_map(|s| s.strip_prefix("entrypoints "))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(entries.len(), 2);
    for name in ["alpha", "beta"] {
        let entry = entries[&format!("{name}:/user/entry")]
            .connect(&remote)
            .unwrap();
        let result = entry
            .ask(
                Box::new(parrot_node::WasmAsk {
                    type_key: "up".into(),
                    payload: 7u64.to_le_bytes().to_vec(),
                }),
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        assert_eq!(
            result.downcast::<parrot_node::WasmReply>().unwrap().0,
            8u64.to_le_bytes()
        );
    }
    let (finished, active) = record(&directory).await;
    assert!(finished > revision && active["activation"].is_null());
    assert_eq!(active["activation_sequence"], 1);
    assert_eq!(active["attempt"], staged["attempt"]);
    assert_eq!(active["generations"], staged["generations"]);
    invoke(command(next, "retire"), None).await;
    assert_eq!(record(&directory).await.1["retiring"], true);
    invoke(command(first, "stage"), Some("release is retiring")).await;
    println!("two of three voters: resumed sequence 1 at revision {revision} -> {finished}; both entrypoints returned 8; retirement sealed");
    remote.shutdown().await.unwrap();
}
