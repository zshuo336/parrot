// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_remote::component_instance::ComponentAddress;
use serde_json::Value;
use std::{collections::BTreeMap, fs, os::unix::process::ExitStatusExt, process::Output};
#[path = "release_controller/partition.rs"]
mod partition;
#[path = "release_controller/retirement.rs"]
mod retirement;

#[derive(PartialEq)]
enum Failure {
    Kill,
    KillWithExternalRoutes,
    Partition,
    PartitionBeforeHold,
    RetireWithPendingForward,
}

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
    exercise(Failure::Kill).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a separately built PARROT_TEST_APP_BINARY with parrot-app/host"]
async fn resume_recovers_native_route_without_original_target_files() {
    exercise(Failure::KillWithExternalRoutes).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a separately built PARROT_TEST_APP_BINARY with parrot-app/host"]
async fn live_minority_controller_cannot_replay_after_takeover() {
    exercise(Failure::Partition).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a separately built PARROT_TEST_APP_BINARY with parrot-app/host"]
async fn delayed_publish_expires_before_host_observes_successor() {
    exercise(Failure::PartitionBeforeHold).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a separately built PARROT_TEST_APP_BINARY with parrot-app/host"]
async fn retirement_preserves_forwarded_call_and_resumes_after_controller_exit() {
    exercise(Failure::RetireWithPendingForward).await;
}

async fn exercise(failure: Failure) {
    let routed = failure == Failure::KillWithExternalRoutes;
    let before_hold = failure == Failure::PartitionBeforeHold;
    let partition = before_hold || failure == Failure::Partition;
    let delayed_host = usize::from(before_hold);
    let binary = std::env::var_os("PARROT_TEST_APP_BINARY").expect("release CLI");
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let mut hosts = WORKERS.to_vec();
    if routed {
        hosts.push("native.test");
    }
    let (voters, mut children, remote, directory) =
        singleton::directory_fixture(root, &CONTROLLERS, &hosts).await;
    let (split, switch) = tokio::sync::watch::channel(false);
    let mut original_voters = voters.clone();
    if partition {
        for route in &mut original_voters {
            let relay = network_partition::relay(&route.parse().unwrap(), switch.clone()).await;
            *route = format!("tcp://{}@{}", relay.node_id, relay.addr);
        }
    }
    let mut delay = None;
    let mut forwarding = None;
    let mut ports = cluster::reserve_ports(hosts.len());
    let addresses: Vec<_> = hosts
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
        let mut seeds = routes[..i].to_vec();
        if failure == Failure::RetireWithPendingForward && i == 1 {
            let (proxy, gate) = partition::Delay::listen(&addresses[0]).await;
            seeds[0] = format!("tcp://{}@{}", proxy.node_id, proxy.addr);
            forwarding = Some(gate);
        }
        let admins = [CONTROLLERS[0], CONTROLLERS[1], AUDITOR];
        let mut policy = format!(
            "[remote.node]\nnode_id={name:?}\nbind={:?}\nseeds={seeds:?}\n{}admin_nodes={admins:?}\n[remote.security.actor_acl]\n'/user/{component}'=[{AUDITOR:?},{:?}]\n'/wiring/{component}/entry'=[{AUDITOR:?}]\n",
            addresses[i].addr.to_string(), security(root, name), WORKERS[1-i]
        );
        if partition && i == delayed_host {
            // The relay queues the observer's upload for an election. Keep
            // sending heartbeats but allow the buffered RPC to outlive the lease.
            policy.push_str("[remote.transport]\nheartbeat_max_loss=30\n");
        }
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
        if partition && i == delayed_host {
            delay = Some(partition::Delay::connect(&remote, &addresses[i]).await);
        } else {
            remote.connect(&addresses[i]).await.unwrap();
        }
        inventory.push_str(&format!(
            "[{name:?}]\nengine='parrot'\nrole={component:?}\nrealm=''\nlabels=[]\n"
        ));
        manifest.push_str(&format!("\n[[components]]\nname={component:?}\nengine='parrot'\nplacement={{role={component:?}}}\nartifact={{Wasm={{uri='{uri}',digest='sha256:6d3140b431d842807cb9e3e0ffe34d2e1e1138af946164f3cb350202ac00788e'}}}}\n[[wiring]]\nfrom='{component}:/user/entry'\nto='{other}:/user/{other}'\nqos='lan'\n"));
    }
    if routed {
        let name = hosts[2];
        let config = root.join("native-host.toml");
        let admins = [CONTROLLERS[0], CONTROLLERS[1], AUDITOR];
        fs::write(&config, format!(
            "[remote.node]\nnode_id={name:?}\nbind={:?}\nseeds={:?}\n{}admin_nodes={admins:?}\n[remote.security.actor_acl]\n'/user/next-service'=['beta.test']\n",
            addresses[2].addr.to_string(), &routes[..2], security(root, name)
        )).unwrap();
        drop(ports[2].take());
        let mut worker = launch_command(&config)
            .env("PARROT_ACTORS", "")
            .spawn()
            .unwrap();
        ready(&mut worker).await;
        children.push(worker);
    }
    for name in CONTROLLERS {
        let voters = if name == CONTROLLERS[0] {
            &original_voters
        } else {
            &voters
        };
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
            work.join("activation.toml"),
            format!(
                "[remote.node]\nnode_id={name:?}\nbind='127.0.0.1:0'\nseeds={routes:?}\n{}",
                security(root, name)
            ),
        )
        .unwrap();
        fs::write(
            work.join("controller.toml"),
            format!(
                "[remote.node]\nnode_id={name:?}\nbind='127.0.0.1:0'\nseeds={:?}\n{}",
                &routes[..2],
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
                if action == "activate" {
                    "activation.toml"
                } else {
                    "controller.toml"
                },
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
    let mut initial = command(first, "activate");
    if let Some(forwarding) = forwarding {
        let output = invoke(initial, None).await;
        let entries = String::from_utf8(output.stdout).unwrap();
        let entries = serde_json::from_str(
            entries
                .lines()
                .find_map(|line| line.strip_prefix("entrypoints "))
                .unwrap(),
        )
        .unwrap();
        let (proxy, start) = partition::Delay::listen(&addresses[0]).await;
        let config = root.join(next).join("controller.toml");
        let text = fs::read_to_string(&config).unwrap().replace(
            &routes[0],
            &format!("tcp://{}@{}", proxy.node_id, proxy.addr),
        );
        fs::write(config, text).unwrap();
        retirement::interrupt(
            &remote,
            &directory,
            entries,
            forwarding,
            start,
            command(next, "retire"),
            command(first, "retire"),
        )
        .await;
        remote.shutdown().await.unwrap();
        return;
    }
    if routed {
        let target = root.join(first).join("native");
        fs::create_dir(&target).unwrap();
        fs::create_dir(target.join("journal")).unwrap();
        fs::write(target.join("manifest.toml"), "name='next'\nversion='2.0.0'\n[[components]]\nname='next-service'\nengine='parrot'\nartifact={Props={factory='deploy.counter'}}\n").unwrap();
        fs::write(
            target.join("inventory.toml"),
            "['native.test']\nengine='parrot'\nrole='native'\nrealm=''\nlabels=[]\n",
        )
        .unwrap();
        fs::write(
            target.join("controller.toml"),
            format!(
                "[remote.node]\nnode_id={first:?}\nbind='127.0.0.1:0'\nseeds={:?}\n{}",
                &routes[2..],
                security(root, first)
            ),
        )
        .unwrap();
        fs::write(target.join("routes.toml"), "manifest='manifest.toml'\ninventory='inventory.toml'\njournal='journal'\n[aliases]\n'beta:/user/entry'='next-service:/user/next-service'\n").unwrap();
        let mut stage = Command::new(&binary);
        stage
            .current_dir(&target)
            .args([
                "stage",
                "--config",
                "controller.toml",
                "--manifest",
                "manifest.toml",
                "--inventory",
                "inventory.toml",
                "--journal",
                "journal",
            ])
            .kill_on_drop(true);
        invoke(stage, None).await;
        initial.args(["--release-routes", "native/routes.toml"]);
    }
    let (_, staged) = record(&directory).await;
    assert_eq!(staged["generations"].as_object().unwrap().len(), 2);
    let (backpressure, output) = blocked_output::full_output();
    let mut original = initial
        .stdout(output)
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    drop(initial); // The command also owns a writer for the progress socket.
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
    let mut replay = if let Some(delay) = delay {
        let replay = partition::Replay::capture(
            remote.component_peer(WORKERS[delayed_host]).unwrap(),
            &pending,
            revision,
            decision,
            before_hold,
        )
        .await;
        let queued = replay.queue(delay, before_hold).await;
        split.send(true).unwrap();
        Some(queued)
    } else {
        original.kill().await.unwrap();
        assert_eq!(original.wait().await.unwrap().signal(), Some(libc::SIGKILL));
        None
    };
    if routed {
        fs::remove_dir_all(root.join(first).join("native")).unwrap();
        assert!(!root.join(next).join("native").exists());
    }
    if replay.is_none() {
        children[2].kill().await.unwrap(); // only two of three voters available
    }
    if !partition || before_hold {
        invoke(
            command(next, "retire"),
            Some("finish the pending activation"),
        )
        .await;
        assert_eq!(record(&directory).await, (revision, pending.clone()));
    }
    if before_hold {
        // Retire acquired leadership but refused the pending activation without
        // sending any wiring command. Beta still has the original reservation.
        assert!(
            matches!(directory.observe(RESOURCE, Duration::from_secs(5)).await.unwrap(),
            OwnershipStatus::Applied {outcome: OwnershipOutcome::Observed(Some(owner)), ..} if owner.holder.as_deref() == Some(next))
        );
        let (release, reply) = replay.take().unwrap();
        release.send(false).unwrap();
        reply.await.unwrap();
        assert!(original.try_wait().unwrap().is_none());
        assert!(beta.status("/_wiring/held/beta").await.is_ok());
        assert_eq!(record(&directory).await, (revision, pending.clone()));
    }
    let mut recovery = command(next, "activate");
    if routed {
        let work = root.join(next);
        let config = work.join("activation.toml");
        let all_hosts = fs::read(&config).unwrap();
        fs::copy(work.join("controller.toml"), &config).unwrap();
        let mut incomplete = command(next, "activate");
        incomplete.arg("--resume");
        invoke(
            incomplete,
            Some("each inventory node needs a configured seed"),
        )
        .await;
        assert_eq!(record(&directory).await, (revision, pending));
        fs::write(config, all_hosts).unwrap();
        recovery.arg("--resume");
    }
    let resumed = invoke(recovery, None).await;
    if let Some((release, reply)) = replay {
        assert!(original.try_wait().unwrap().is_none());
        release.send(false).unwrap();
        reply.await.unwrap();
    }
    if partition {
        let completed = record(&directory).await;
        backpressure.set_nonblocking(true).unwrap();
        let mut reader = tokio::net::UnixStream::from_std(backpressure).unwrap();
        let drain =
            tokio::spawn(async move { tokio::io::copy(&mut reader, &mut tokio::io::sink()).await });
        let exit = tokio::time::timeout(Duration::from_secs(10), original.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), drain)
            .await
            .expect("old controller progress socket stayed open")
            .unwrap()
            .unwrap();
        assert!(
            !exit.status.success()
                && String::from_utf8_lossy(&exit.stderr).contains("leadership lost"),
            "{exit:?}"
        );
        assert_eq!(record(&directory).await, completed);
        split.send(false).unwrap();
    }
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
        if routed && name == "beta" {
            let count = entry
                .ask(Box::new(parrot_node::NInc(41)), Duration::from_secs(5))
                .await
                .unwrap()
                .downcast::<parrot_node::NTotal>()
                .unwrap();
            assert_eq!(count.0, 41);
            continue;
        }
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
    if routed {
        println!("original target files removed; two voters resumed sequence 1; Wasm returned 8; native returned 41; retirement sealed");
    } else if before_hold {
        println!("successor elected before host Hold; delayed Publish expired; beta stayed held; resumed sequence 1; both entries returned 8");
    } else if partition {
        println!("live old controller isolated from all voters; queued publish rejected by epoch; unfenced hold and publish rejected; sequence 1 retained; both entries returned 8");
    } else {
        println!("two of three voters: resumed sequence 1 at revision {revision} -> {finished}; both entrypoints returned 8; retirement sealed");
    }
    remote.shutdown().await.unwrap();
}
