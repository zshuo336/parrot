// SPDX-License-Identifier: AGPL-3.0-only
use super::{
    mirror_generation::{deploy_and_observe, reconcile, SOURCE, TARGET},
    *,
};
use parrot::thread::{context::ThreadContext, system::ThreadActorSystem};
use parrot_api::{
    actor::{Actor, ActorState, EmptyConfig},
    address::ActorRef,
    errors::ActorError,
    types::{ActorResult, BoxedFuture, BoxedMessage},
};
use parrot_app::{
    orchestrator::{
        mirror::MirrorIntentPhase, DesiredStateStore, FileStateStore, MirrorSupervisor, SystemClock,
    },
    AppManifest,
};
use parrot_node::{configuration::NodeSettings, runtime::RunningNode, NInc, NTotal};
use parrot_remote::mirror_control::{MirrorControl, MirrorControlReply, MirrorTarget};
use std::{fs, io::Write, path::Path};

const DIR: &str = "PARROT_TEST_MIRROR_LEDGER_NODE";
const LIMIT: Duration = Duration::from_secs(30);
#[path = "mirror_ledger/playback.rs"]
mod playback;

pub(super) async fn wait_file(path: &Path) {
    tokio::time::timeout(LIMIT, async {
        while !path.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("missing {}", path.display()));
}

struct Ledger(PathBuf, parrot_api::published_state::StatePublisher);
impl Actor for Ledger {
    type Config = EmptyConfig;
    type Context = ThreadContext<Self>;
    fn state(&self) -> ActorState {
        ActorState::Running
    }
    fn receive_message<'a>(
        &'a mut self,
        msg: BoxedMessage,
        _: &'a mut Self::Context,
    ) -> BoxedFuture<'a, ActorResult<BoxedMessage>> {
        Box::pin(async move {
            let amount = msg
                .downcast::<NInc>()
                .map_err(|_| ActorError::MessageHandlingError("expected increment".into()))?
                .0;
            if amount == 41 {
                fs::write(self.0.join("handling"), []).unwrap();
                wait_file(&self.0.join("release")).await;
            }
            let mut file = fs::OpenOptions::new()
                .append(true)
                .open(self.0.join("ledger"))
                .unwrap();
            writeln!(file, "{amount}").unwrap();
            file.sync_data().unwrap();
            self.1.publish(&amount.to_string()).unwrap();
            if amount == 41 && self.0.join("hold-after-sync").exists() {
                fs::write(self.0.join("synced"), []).unwrap();
                wait_file(&self.0.join("return")).await;
            }
            Ok(Box::new(NTotal(amount)) as BoxedMessage)
        })
    }
}

fn spawn_ledger(
    engine: Arc<ThreadActorSystem>,
    path: String,
    _: Option<toml::Table>,
) -> BoxedFuture<'static, ActorResult<BoxedActorRef>> {
    Box::pin(async move {
        let dir = std::env::var_os(DIR)
            .ok_or_else(|| ActorError::InitializationError("missing ledger directory".into()))?;
        let state = parrot_api::published_state::StatePublisher::new("0").unwrap();
        let view = state.view();
        let actor = engine
            .spawn_at(Ledger(dir.into(), state), &path, None, Default::default())
            .await
            .map_err(|e| ActorError::InitializationError(e.to_string()))?;
        Ok(Box::new(actor.with_published_state(view)) as BoxedActorRef)
    })
}
parrot_api::message::inventory::submit! {
    parrot_app::host::ThreadPropsFactory { name:"test.mirror.ledger",spawn:spawn_ledger }
}

async fn ledger_node(dir: PathBuf) {
    let settings = NodeSettings::from_environment(|key| match key {
        "PARROT_CONFIG" => Some(dir.join("target.toml").into_os_string()),
        "PARROT_MIRROR_RECEIPT_DIR" if dir.join("receipts").is_dir() => {
            Some(dir.join("receipts").into_os_string())
        }
        "PARROT_ACTORS" => Some("".into()),
        _ => None,
    })
    .unwrap();
    let node = RunningNode::start(&settings).await.unwrap();
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("ledger"))
        .unwrap();
    fs::write(
        dir.join("ready.tmp"),
        node.remote.local_addr().unwrap().to_string(),
    )
    .unwrap();
    fs::rename(dir.join("ready.tmp"), dir.join("ready")).unwrap();
    wait_file(&dir.join("finish")).await;
    node.shutdown().await.unwrap();
}

pub(super) async fn increment(
    client: &Arc<RemoteActorSystem>,
    node: &str,
    component: &str,
    amount: u64,
) -> u64 {
    client
        .remote_ref(&format!("parrot://{node}/user/{component}"))
        .unwrap()
        .send_with_timeout(Box::new(NInc(amount)), Some(LIMIT))
        .await
        .unwrap()
        .downcast::<NTotal>()
        .unwrap()
        .0
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn accepted_shadow_finishes_before_target_responsibility_is_released() {
    if let Some(dir) = std::env::var_os(DIR) {
        return Box::pin(ledger_node(dir.into())).await;
    }
    Box::pin(exercise_slow_ledger(Journal::Fresh)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn legacy_allocation_recovers_with_a_target_mailbox_receipt() {
    Box::pin(exercise_slow_ledger(Journal::Allocated)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn applied_legacy_mirror_waits_for_its_original_target_mailbox() {
    Box::pin(exercise_slow_ledger(Journal::Applied)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unconfirmed_legacy_delivery_remains_owned_after_restart() {
    Box::pin(exercise_slow_ledger(Journal::Unconfirmed)).await;
}

#[derive(PartialEq, Eq)]
enum Journal {
    Fresh,
    Allocated,
    Applied,
    Unconfirmed,
}

pub(super) async fn start_ledger_node(dir: &Path) -> (tokio::process::Child, NodeAddr) {
    start_ledger_binary(dir, &std::env::current_exe().unwrap()).await
}

pub(super) async fn start_ledger_binary(
    dir: &Path,
    binary: &Path,
) -> (tokio::process::Child, NodeAddr) {
    start_ledger_with_seed(dir, binary, None).await
}

async fn start_ledger_with_seed(
    dir: &Path,
    binary: &Path,
    source: Option<&NodeAddr>,
) -> (tokio::process::Child, NodeAddr) {
    let seeds: Vec<_> = source
        .iter()
        .map(|a| format!("tcp://{}@{}", a.node_id, a.addr))
        .collect();
    fs::write(
        dir.join("target.toml"),
        format!(
            r#"
[remote.node]
node_id = "{TARGET}"
scheme = "tcp"
bind = "127.0.0.1:0"
seeds = {seeds:?}
[remote.security]
mode = "mtls"
admin_nodes = ["operator.test", "second-node.test", "observer.test", "z-source.test", "debug-reader.test"]
cert_path = "{d}/{TARGET}.crt"
key_path = "{d}/{TARGET}.key"
ca_path = "{d}/ca.pem"
"#,
            d = dir.display()
        ),
    )
    .unwrap();
    start_configured_ledger(dir, binary, TARGET).await
}

pub(super) async fn start_configured_ledger(
    dir: &Path,
    binary: &Path,
    node: &str,
) -> (tokio::process::Child, NodeAddr) {
    let target_proc = tokio::process::Command::new(binary)
        .args([
            "--exact",
            "mirror_ledger::accepted_shadow_finishes_before_target_responsibility_is_released",
            "--nocapture",
        ])
        .env(DIR, dir)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    wait_file(&dir.join("ready")).await;
    let target_addr = NodeAddr::tcp(
        node,
        fs::read_to_string(dir.join("ready"))
            .unwrap()
            .parse()
            .unwrap(),
    );
    (target_proc, target_addr)
}

pub(super) fn ledger_manifest() -> AppManifest {
    AppManifest::from_toml(
        r#"
name='slow-ledger'
version='1.0.0'
[[components]]
name='reader'
engine='parrot'
artifact={Props={factory='deploy.counter'}}
[[components]]
name='ledger'
engine='parrot'
artifact={Props={factory='test.mirror.ledger'}}
[[components]]
name='neighbor'
engine='parrot'
artifact={Props={factory='deploy.counter'}}
[[mirrors]]
source='reader'
shadow='ledger'
delivery_timeout_ms=2500
"#,
    )
    .unwrap()
}

async fn inspect_ledger_cli(
    dir: &Path,
    address: &NodeAddr,
    binary: &std::ffi::OsStr,
    slot: parrot_remote::mirror_control::MirrorSessionId,
    target: &MirrorTarget,
    id: uuid::Uuid,
    live: bool,
) {
    let scope = dir.join("debug-scope.json");
    fs::write(
        &scope,
        serde_json::to_vec(&serde_json::json!({"slot":slot,"target":target})).unwrap(),
    )
    .unwrap();
    for identity in ["debug-reader.test", "ordinary.test"] {
        let config = dir.join(format!("{identity}.toml"));
        let d = dir.display();
        fs::write(
            &config,
            format!(
                r#"
[remote.node]
node_id = "{identity}"
scheme = "tcp"
bind = "127.0.0.1:0"
seeds = ["tcp://{TARGET}@{}"]
[remote.security]
mode = "mtls"
cert_path = "{d}/{identity}.crt"
key_path = "{d}/{identity}.key"
ca_path = "{d}/ca.pem"
"#,
                address.addr
            ),
        )
        .unwrap();
        let output = tokio::process::Command::new(binary)
            .arg("mirror-debug")
            .arg("--config")
            .arg(&config)
            .arg("--scope")
            .arg(&scope)
            .arg("inspect")
            .arg(id.to_string())
            .kill_on_drop(true)
            .output()
            .await
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        if identity == "ordinary.test" {
            assert!(
                !output.status.success(),
                "ordinary client read business state"
            );
            assert!(
                stderr.contains("authorized")
                    || stderr.contains("Forbidden")
                    || stderr.contains("0x0403"),
                "{stderr}"
            );
        } else if live {
            assert!(output.status.success(), "{stderr}");
            let reply: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(reply["business_state"]["value"], "37");
            assert_eq!(reply["business_state"]["view_id"], id.to_string());
            eprintln!(
                "remote CLI {}",
                String::from_utf8_lossy(&output.stdout).trim()
            );
        } else {
            assert!(!output.status.success());
            assert!(stderr.contains("binding is unavailable"), "{stderr}");
        }
    }
    if let Some(exchange) = std::env::var_os("PARROT_MIRROR_OPERATOR_EXCHANGE") {
        let exchange = PathBuf::from(exchange);
        let phase = if live { "live" } else { "retired" };
        if live {
            for name in [
                "debug-reader.test.crt",
                "debug-reader.test.key",
                "debug-scope.json",
            ] {
                fs::copy(dir.join(name), exchange.join(name)).unwrap();
            }
            fs::write(
                exchange.join("inspection.json"),
                serde_json::to_vec(&serde_json::json!({
                    "port":address.addr.port(), "node":address.node_id, "view_id":id
                }))
                .unwrap(),
            )
            .unwrap();
        }
        fs::write(exchange.join(phase), []).unwrap();
        wait_file(&exchange.join(format!("{phase}-checked"))).await;
    }
}

async fn exercise_slow_ledger(journal_format: Journal) {
    let applied_legacy = matches!(journal_format, Journal::Applied | Journal::Unconfirmed);
    let temp = Temp::new();
    let dir = &temp.0;
    let issue = issue_credentials(&temp);
    issue(TARGET);
    issue(SOURCE);
    let operator = issue("operator.test");
    let observer = RemoteActorSystem::new(
        RemoteConfig::tcp("observer.test", None).with_mtls(issue("observer.test"), []),
        Arc::new(Empty),
    )
    .unwrap();
    let external = if journal_format == Journal::Fresh
        && std::env::var_os("PARROT_NATIVE_PEER_EXCHANGE").is_some()
    {
        Some(external_peer(&temp, SOURCE).await)
    } else {
        None
    };
    let (mut target_proc, target_addr) =
        start_ledger_with_seed(dir, &std::env::current_exe().unwrap(), external.as_ref()).await;
    let (mut source_proc, source_addr) = match external {
        Some(addr) => (None, addr),
        None => {
            let (child, addr) = start_node(&temp, SOURCE, "tcp", Some(&target_addr)).await;
            (Some(child), addr)
        }
    };
    let client = RemoteActorSystem::new(
        RemoteConfig::tcp("operator.test", None).with_mtls(operator, []),
        Arc::new(Empty),
    )
    .unwrap();
    client.start().await.unwrap();
    for addr in [&source_addr, &target_addr] {
        client.connect(addr).await.unwrap();
    }
    observer.start().await.unwrap();
    observer.connect(&target_addr).await.unwrap();
    let manifest = ledger_manifest();
    let state = deploy_and_observe(&client, &manifest, &[SOURCE, TARGET, TARGET]).await;
    let journal = dir.join("journal");
    fs::create_dir(&journal).unwrap();
    let open = || {
        MirrorSupervisor::open(
            &journal,
            manifest.clone(),
            Arc::new(SystemClock),
            Default::default(),
        )
        .unwrap()
    };
    let mut controller = open();
    if journal_format != Journal::Fresh {
        controller.reconcile_once(&state, &client).await.unwrap();
        drop(controller);
        let store = FileStateStore::open(&journal, Default::default()).unwrap();
        let mut snapshot = store.latest().unwrap().unwrap();
        let entry = snapshot.mirrors.get_mut(SOURCE).unwrap();
        assert_eq!(entry.phase, MirrorIntentPhase::Allocating);
        // The old controller recorded its candidate before sending Allocate.
        // Simulate a restart after the source accepted it, before the next commit.
        client
            .control_mirror(
                SOURCE,
                MirrorControl::Allocate {
                    owner: entry.owner.clone(),
                    session: entry.session,
                },
            )
            .await
            .unwrap();
        entry.target_slots = None;
        if applied_legacy {
            client
                .control_mirror(
                    SOURCE,
                    MirrorControl::Apply {
                        session: entry.session,
                        revision: entry.revision,
                        policies: entry.policies.clone(),
                    },
                )
                .await
                .unwrap();
            entry.phase = MirrorIntentPhase::Applied;
        }
        let revision = snapshot.revision;
        snapshot.revision += 1;
        store.commit(Some(revision), &snapshot).unwrap();
        drop(store);
        controller = open();
        assert!(controller.responsibilities()[SOURCE].target_slots.is_none());
    }
    if !applied_legacy {
        reconcile(&mut controller, &state, &client).await;
    }
    let entry = &controller.responsibilities()[SOURCE];
    let selector = &entry.policies[0].shadow_path;
    let slot = if applied_legacy {
        // No target slot was allocated by this legacy controller. This read
        // lets the independent connection observe the first recovery binding.
        observer
            .control_mirror(TARGET, MirrorControl::TargetCandidate)
            .await
            .unwrap()
            .session()
    } else {
        entry
            .target_slots
            .as_ref()
            .expect("applied mirror must own its target mailbox receipt")[selector]
    };
    let binding = MirrorTarget {
        source: SOURCE.into(),
        source_session: entry.session,
        address: parrot_remote::mirror::parse_instance_shadow(selector).unwrap(),
    };
    let inspect = MirrorControl::InspectTarget {
        session: slot,
        target: binding.clone(),
    };
    if !applied_legacy {
        assert!(matches!(
            observer
                .control_mirror(TARGET, inspect.clone())
                .await
                .unwrap(),
            MirrorControlReply::BoundTarget { .. }
        ));
    }
    assert_eq!(increment(&client, SOURCE, "reader", 37).await, 37);
    assert_eq!(increment(&client, SOURCE, "reader", 41).await, 78);
    wait_file(&dir.join("handling")).await;
    assert_eq!(fs::read_to_string(dir.join("ledger")).unwrap(), "37\n");
    let read = |id| MirrorControl::ReadTargetState {
        session: slot,
        target: binding.clone(),
        view_id: id,
    };
    let mut view_id = None;
    if journal_format == Journal::Fresh {
        let reply = observer.control_mirror(TARGET, read(None)).await.unwrap();
        let MirrorControlReply::TargetState {
            business_state: Some(value),
            ..
        } = reply
        else {
            panic!("missing target projection: {reply:?}");
        };
        assert_eq!(value.value, "37");
        view_id = Some(value.view_id);
        if let Some(binary) = std::env::var_os("PARROT_TEST_APP_BINARY") {
            issue("debug-reader.test");
            issue("ordinary.test");
            inspect_ledger_cli(
                dir,
                &target_addr,
                &binary,
                slot,
                &binding,
                value.view_id,
                true,
            )
            .await;
        }
        assert!(observer
            .control_mirror(TARGET, read(Some(uuid::Uuid::nil())))
            .await
            .is_err());
        eprintln!("committed shadow=37; second primary reply=78; stale view refused");
    }
    let mut removed = manifest.clone();
    removed.mirrors.clear();
    controller.submit(removed).unwrap();
    if journal_format == Journal::Unconfirmed {
        let pid = target_proc.id().unwrap().to_string();
        let signal = |action: &str| {
            assert!(std::process::Command::new("kill")
                .args([action, &pid])
                .status()
                .unwrap()
                .success());
        };
        signal("-STOP");
        assert_eq!(increment(&client, SOURCE, "reader", 47).await, 125);
        let error = controller
            .reconcile_once(&state, &client)
            .await
            .unwrap_err();
        assert!(
            error.contains("lacks a target admission receipt"),
            "{error}"
        );
        drop(controller);
        signal("-CONT");
        fs::write(dir.join("release"), []).unwrap();
        let mut recovered = open();
        let retry = recovered.reconcile_once(&state, &client).await.unwrap_err();
        assert!(
            retry.contains("lacks a target admission receipt"),
            "{retry}"
        );
        assert_eq!(
            recovered.responsibilities()[SOURCE].phase,
            MirrorIntentPhase::Closing
        );
        assert_eq!(increment(&client, TARGET, "neighbor", 7).await, 7);
        stop_node(source_proc.as_mut().unwrap(), "unconfirmed legacy source").await;
        fs::write(dir.join("finish"), []).unwrap();
        assert!(tokio::time::timeout(LIMIT, target_proc.wait())
            .await
            .unwrap()
            .unwrap()
            .success());
        let ledger = fs::read_to_string(dir.join("ledger")).unwrap();
        assert!(
            matches!(ledger.as_str(), "37\n41\n" | "37\n41\n47\n"),
            "{ledger:?}"
        );
        eprintln!("unconfirmed ledger={ledger:?} retained=1 retry={retry}");
        client.shutdown().await.unwrap();
        observer.shutdown().await.unwrap();
        return;
    }
    if applied_legacy {
        controller.reconcile_once(&state, &client).await.unwrap();
        drop(controller);
        controller = open();
        let pending = &controller.responsibilities()[SOURCE];
        assert_eq!(pending.phase, MirrorIntentPhase::CapturingLegacyTargets);
        assert!(pending.target_slots.as_ref().unwrap().is_empty());
    }
    {
        let close = controller.reconcile_once(&state, &client);
        tokio::pin!(close);
        let observe = async {
            loop {
                match observer.control_mirror(TARGET, inspect.clone()).await {
                    Err(e) if e.to_string().contains("target slot is closing") => break,
                    Err(e)
                        if applied_legacy
                            && e.to_string().contains("target slot status unknown") =>
                    {
                        tokio::task::yield_now().await
                    }
                    Ok(MirrorControlReply::Retired { .. }) => break,
                    Ok(MirrorControlReply::BoundTarget { .. }) => tokio::task::yield_now().await,
                    other => panic!("unexpected target observation: {other:?}"),
                }
            }
        };
        tokio::pin!(observe);
        tokio::time::timeout(LIMIT,async {
            tokio::select! {
                result=&mut close=>{result.unwrap();},
                ()=&mut observe=>{let _=tokio::time::timeout(Duration::from_millis(100),&mut close).await;}
            }
        }).await.unwrap();
    }
    drop(controller);
    let mut recovered = open();
    let before = fs::read_to_string(dir.join("ledger")).unwrap();
    let count = recovered.responsibilities().len();
    eprintln!("handler_blocked ledger={before:?} recovered_responsibilities={count}");
    assert_eq!(before, "37\n");
    assert_eq!(
        count, 1,
        "retirement completed before the shadow handler's write"
    );
    assert_eq!(increment(&client, TARGET, "neighbor", 7).await, 7);
    if let Some(source) = &mut source_proc {
        stop_node(source, "retired source").await;
    }
    if let Some(id) = view_id {
        let error = observer
            .control_mirror(TARGET, read(Some(id)))
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("binding is unavailable"),
            "{error}"
        );
    }
    {
        let retry = recovered.reconcile_once(&state, &client);
        tokio::pin!(retry);
        assert!(tokio::time::timeout(Duration::from_millis(100), &mut retry)
            .await
            .is_err());
        fs::write(dir.join("release"), []).unwrap();
        tokio::time::timeout(LIMIT, retry).await.unwrap().unwrap();
    }
    assert!(recovered.responsibilities().is_empty());
    assert_eq!(fs::read_to_string(dir.join("ledger")).unwrap(), "37\n41\n");
    assert_eq!(increment(&client, TARGET, "ledger", 53).await, 53);
    if let Some(id) = view_id {
        let error = observer
            .control_mirror(TARGET, read(Some(id)))
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("binding is unavailable"),
            "{error}"
        );
        if let Some(binary) = std::env::var_os("PARROT_TEST_APP_BINARY") {
            inspect_ledger_cli(dir, &target_addr, &binary, slot, &binding, id, false).await;
        }
        eprintln!("retired slot refused while the original actor committed 53");
    }
    fs::write(dir.join("finish"), []).unwrap();
    assert!(tokio::time::timeout(LIMIT, target_proc.wait())
        .await
        .unwrap()
        .unwrap()
        .success());
    let final_ledger = fs::read_to_string(dir.join("ledger")).unwrap();
    assert_eq!(final_ledger, "37\n41\n53\n");
    eprintln!(
        "target_exited ledger={final_ledger:?} remaining_responsibilities=0 neighbor_total=7"
    );
    client.shutdown().await.unwrap();
    observer.shutdown().await.unwrap();
}
