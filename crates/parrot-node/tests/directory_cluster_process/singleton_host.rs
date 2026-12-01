// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
#[path = "singleton_commands.rs"]
mod commands;
use parrot_api::system::ActorSystem;
use parrot_api::{
    actor::{Actor, ActorState},
    address::ActorPath,
    context::ActorContext,
    errors::ActorError,
    types::{ActorResult, BoxedFuture, BoxedMessage},
};
use parrot_node::{
    singleton::{SingletonConfig, SingletonEntity},
    NGet, NGot, NPut,
};
use parrot_remote::swim::MemberStatus;
use std::{
    any::Any,
    sync::atomic::{AtomicUsize, Ordering},
};
use tokio::{
    io::AsyncWriteExt,
    sync::{watch, Notify},
    time::Instant,
};

const PATH: &str = "/singletons/counter";
const WAIT: Duration = Duration::from_secs(5);
const OBSERVER: &str = "business-observer.test";
struct Account {
    entity: SingletonEntity,
    total: u64,
    value_revision: Option<u64>,
    drops: Arc<AtomicUsize>,
    resume: Arc<Notify>,
    directory: OwnershipClusterClient,
}
impl Drop for Account {
    fn drop(&mut self) {
        self.drops.fetch_add(1, Ordering::SeqCst);
    }
}
impl Actor for Account {
    type Context = dyn ActorContext;
    type Config = Box<dyn Any + Send>;
    fn state(&self) -> ActorState {
        ActorState::Running
    }
    fn receive_message<'a>(
        &'a mut self,
        msg: BoxedMessage,
        _: &'a mut Self::Context,
    ) -> BoxedFuture<'a, ActorResult<BoxedMessage>> {
        Box::pin(async move {
            if let Some(NPut(id, amount)) = msg.downcast_ref::<NPut>() {
                let value = self.total + amount.parse::<u64>().unwrap();
                let grant = self.entity.revision()?;
                if id == "delayed" {
                    let in_flight = OwnershipCommand::WriteValue {
                        resource: PATH.into(),
                        generation: grant,
                        expected_revision: self.value_revision,
                        value: value.to_be_bytes().to_vec(),
                    };
                    println!("HANDLER_WAITING");
                    self.resume.notified().await;
                    let rejected = self
                        .entity
                        .write_in_window(
                            1,
                            id,
                            grant,
                            self.value_revision,
                            value.to_be_bytes().to_vec(),
                            WAIT,
                        )
                        .await
                        .unwrap_err();
                    assert!(
                        rejected.to_string().contains("singleton lease lost"),
                        "{rejected}"
                    );
                    let replay = self
                        .directory
                        .write_in_window(1, id, &in_flight, WAIT)
                        .await
                        .unwrap();
                    assert!(matches!(replay, OwnershipStatus::Applied {
                        outcome: OwnershipOutcome::Rejected {
                            reason: OwnershipRejection::GenerationConflict, current: Some(r),
                        }, ..
                    } if r.generation > grant));
                    // Even a handler that returns success after losing its lease
                    // must not publish a stale business reply.
                    return Ok(Box::new(NGot(Some("stale reply".into()))) as BoxedMessage);
                }
                let result = self
                    .entity
                    .write_in_window(
                        1,
                        id,
                        grant,
                        self.value_revision,
                        value.to_be_bytes().to_vec(),
                        WAIT,
                    )
                    .await?;
                let OwnershipStatus::Applied {
                    outcome: OwnershipOutcome::ValueChanged { value, .. },
                    ..
                } = result
                else {
                    return Err(ActorError::MessageHandlingError(format!(
                        "counter write rejected: {result:?}"
                    )));
                };
                self.total = u64::from_be_bytes(value.value.as_ref().try_into().unwrap());
                self.value_revision = Some(value.revision);
            } else {
                assert!(msg.is::<NGet>());
            }
            Ok(Box::new(NGot(Some(format!(
                "{}:{}",
                self.entity.epoch(),
                self.total
            )))) as BoxedMessage)
        })
    }
}
fn routes(key: &str) -> Vec<NodeAddr> {
    std::env::var(key)
        .unwrap()
        .split(',')
        .map(|r| r.parse().unwrap())
        .collect()
}
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "real business host subprocess for the singleton contract"]
async fn host() {
    let settings = NodeSettings::from_environment(|key| match key {
        "PARROT_CONFIG" => std::env::var_os("SINGLETON_CONFIG"),
        "PARROT_ACTORS" => Some("".into()),
        _ => None,
    })
    .unwrap();
    let node = RunningNode::start(&settings).await.unwrap();
    let (created, dropped) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let (made, lost) = (created.clone(), dropped.clone());
    let resume = Arc::new(Notify::new());
    let handler_resume = resume.clone();
    let command_mode = std::env::var("SINGLETON_COMMANDS").as_deref() == Ok("1");
    let hold = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let command_hold = hold.clone();
    let directory = OwnershipClusterClient::new(
        node.remote.clone(),
        "singleton-process",
        routes("SINGLETON_DIRECTORY"),
    )
    .unwrap();
    let config = SingletonConfig::new(
        "counter",
        routes("SINGLETON_MEMBERS"),
        "singleton-process",
        routes("SINGLETON_DIRECTORY"),
    );
    let router = node
        .install_singleton(
            config,
            Arc::new(move |entity| {
                made.fetch_add(1, Ordering::SeqCst);
                if command_mode {
                    commands::check_unpolled(&entity);
                    return Ok(Box::new(commands::Account {
                        entity,
                        directory: directory.clone(),
                        hold: command_hold.clone(),
                        drops: lost.clone(),
                    }) as parrot_api::engine::RuntimeActor);
                }
                let total = entity.value.as_ref().map_or(0, |v| {
                    u64::from_be_bytes(v.value.as_ref().try_into().unwrap())
                });
                let value_revision = entity.value.as_ref().map(|v| v.revision);
                Ok(Box::new(Account {
                    entity,
                    total,
                    value_revision,
                    drops: lost.clone(),
                    resume: handler_resume.clone(),
                    directory: directory.clone(),
                }))
            }),
        )
        .await
        .unwrap();
    let local = node
        .facade
        .get_actor(&ActorPath::placeholder(router.path()))
        .await
        .unwrap();
    let qualified = node
        .facade
        .get_actor(&ActorPath::placeholder(format!(
            "parrot://{}{PATH}",
            node.remote.config.node_id
        )))
        .await
        .unwrap();
    println!("SINGLETON_READY");
    let mut input = BufReader::new(tokio::io::stdin()).lines();
    while let Some(cmd) = input.next_line().await.unwrap() {
        match cmd.as_str() {
            "status" => println!(
                "COUNTS {} {}",
                created.load(Ordering::SeqCst),
                dropped.load(Ordering::SeqCst)
            ),
            "local" => {
                for r in [&local, &qualified] {
                    let reply = r.send(Box::new(NGet(String::new()))).await.unwrap();
                    println!("LOCAL {}", reply.downcast::<NGot>().unwrap().0.unwrap());
                }
            }
            "stop" => break,
            "hold" => {
                hold.store(true, Ordering::SeqCst);
                println!("HOLD_ARMED");
            }
            "delay" => {
                let actor = local.clone_boxed();
                tokio::spawn(async move {
                    let result = actor
                        .send(Box::new(NPut("delayed".into(), "10000".into())))
                        .await;
                    match result {
                        Ok(_) => println!("DELAYED stale success"),
                        Err(e) => println!("DELAYED {e}"),
                    }
                });
            }
            "resume" => resume.notify_one(),
            _ => panic!("unexpected command"),
        }
    }
    node.shutdown().await.unwrap();
    assert_eq!(
        created.load(Ordering::SeqCst),
        dropped.load(Ordering::SeqCst)
    );
    assert!(local.send(Box::new(NGet(String::new()))).await.is_err());
}
struct Business {
    child: Child,
    lines: tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
}
impl Business {
    async fn start(
        config: &Path,
        members: &[String],
        directory: &[String],
        commands: bool,
    ) -> Self {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "singleton_host::host",
                "--ignored",
                "--nocapture",
            ])
            .env("SINGLETON_CONFIG", config)
            .env("SINGLETON_COMMANDS", if commands { "1" } else { "0" })
            .env("SINGLETON_MEMBERS", members.join(","))
            .env("SINGLETON_DIRECTORY", directory.join(","))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut host = Self { child, lines };
        host.line("SINGLETON_READY").await;
        host
    }
    async fn line(&mut self, prefix: &str) -> String {
        tokio::time::timeout(WAIT, async {
            loop {
                let s = self
                    .lines
                    .next_line()
                    .await
                    .unwrap()
                    .expect("business process exited");
                if s.starts_with(prefix) {
                    return s;
                }
            }
        })
        .await
        .expect("missing business response")
    }
    async fn cmd(&mut self, cmd: &str) {
        self.child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(format!("{cmd}\n").as_bytes())
            .await
            .unwrap();
    }
}
async fn read(actor: &dyn ActorRef) -> ActorResult<(u64, u64)> {
    let reply = actor
        .send_with_timeout(
            Box::new(NGet(String::new())),
            Some(Duration::from_millis(750)),
        )
        .await?;
    Ok(decode(reply))
}
fn decode(msg: BoxedMessage) -> (u64, u64) {
    let r = msg.downcast::<NGot>().unwrap().0.unwrap();
    let (e, v) = r.split_once(':').unwrap();
    (e.parse().unwrap(), v.parse().unwrap())
}
fn host_config(root: &Path, member: &NodeAddr) -> std::path::PathBuf {
    let name = &member.node_id;
    let path = root.join(format!("{name}.toml"));
    let bind = member.addr.to_string();
    let cert = root.join(format!("{name}.pem"));
    let key = root.join(format!("{name}.key"));
    let ca = root.join("ca.pem");
    std::fs::write(&path, format!("[remote.node]\nnode_id={name:?}\nbind={bind:?}\n[remote.security]\nmode='mtls'\ncert_path={cert:?}\nkey_path={key:?}\nca_path={ca:?}\n")).unwrap();
    path
}

async fn advertised(observer: &RemoteActorSystem, target: &NodeAddr, after: u64) -> u64 {
    tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            let members = observer.membership.lock().await;
            if let Some(peer) = members.members.get(&target.node_id) {
                if peer.status == MemberStatus::Alive
                    && peer.incarnation > after
                    && peer.addr.host == target.addr.ip().to_string()
                    && peer.addr.port == target.addr.port()
                    && observer.nodes.endpoint(&target.node_id) == Some(target.clone().into())
                {
                    break peer.incarnation;
                }
            }
            drop(members);
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("observer did not project the owner's SWIM endpoint")
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stable_route_recovers_committed_business_state_after_owner_sigkill() {
    business_recovery(false).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn business_receipt_survives_lost_reply_and_host_restarts() {
    business_recovery(true).await;
}
async fn business_recovery(commands: bool) {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let names = ["business-a.test", "business-b.test"];
    let (directory, mut voters, remote, authority) =
        singleton::directory_fixture(root, &names, &[OBSERVER]).await;
    let mut ports = cluster::reserve_ports(3);
    let members: Vec<_> = names
        .iter()
        .zip(&ports)
        .map(|(n, p)| NodeAddr::tcp(*n, p.as_ref().unwrap().local_addr().unwrap()))
        .collect();
    let addresses: Vec<_> = members
        .iter()
        .map(|m| format!("tcp://{}@{}", m.node_id, m.addr))
        .collect();
    let mut processes = Vec::new();
    let mut partitions = Vec::new();
    for (i, member) in members.iter().enumerate() {
        let cfg = host_config(root, member);
        drop(ports[i].take());
        let (split, switch) = watch::channel(false);
        let mut routes = Vec::new();
        for address in &directory {
            let relay = network_partition::relay(&address.parse().unwrap(), switch.clone()).await;
            routes.push(format!("tcp://{}@{}", relay.node_id, relay.addr));
        }
        partitions.push(split);
        processes.push(Business::start(&cfg, &addresses, &routes, commands).await);
        remote.connect(&members[i]).await.unwrap();
    }
    let initial = tokio::time::timeout(WAIT, async {
        loop {
            if let OwnershipStatus::Applied {
                outcome: OwnershipOutcome::Observed(Some(r)),
                ..
            } = authority.observe(PATH, WAIT).await.unwrap()
            {
                break r;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let owner = names
        .iter()
        .position(|n| Some(*n) == initial.holder.as_deref())
        .unwrap();
    let standby = 1 - owner;
    let entry = remote
        .remote_ref(&format!("parrot://{}{PATH}", names[standby]))
        .unwrap();
    tokio::time::timeout(WAIT, async {
        loop {
            if let Ok((_, value)) = read(&entry).await {
                assert_eq!(value, 0);
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("committed owner did not admit the initial read");
    if commands {
        let config = root.join(format!("{}.toml", names[owner]));
        let last_epoch = commands::replay(
            &entry,
            &mut processes,
            owner,
            &authority,
            Business::start(&config, &addresses, &directory, true),
            &remote,
            &members[owner],
        )
        .await;
        for voter in &mut voters {
            voter.kill().await.unwrap();
        }
        for (voter, address) in voters.iter_mut().zip(&directory) {
            let name = address.parse::<NodeAddr>().unwrap().node_id;
            *voter = start(&root.join(format!("{name}.toml")));
            ready(voter).await;
        }
        let mut cold = Business::start(&config, &addresses, &directory, true).await;
        remote.connect(&members[owner]).await.unwrap();
        let entry = remote
            .remote_ref(&format!("parrot://{}{PATH}", names[owner]))
            .unwrap();
        let cold_epoch = commands::restored(&entry, last_epoch, 17).await;
        assert_eq!(
            commands::credit(&entry, "later", "5").await.unwrap(),
            (last_epoch, 17)
        );
        let retired = commands::credit(&entry, "initial", "7").await.unwrap_err();
        assert!(
            retired.to_string().contains("business window retired"),
            "{retired}"
        );
        assert_eq!(read(&entry).await.unwrap(), (cold_epoch, 17));
        eprintln!("cold_directory voters=3 original_reply_epoch={last_epoch} recovered_epoch={cold_epoch} retired=rejected balance=17");
        cold.cmd("stop").await;
        assert!(tokio::time::timeout(WAIT, cold.child.wait())
            .await
            .unwrap()
            .unwrap()
            .success());
        for voter in &mut voters {
            voter.kill().await.unwrap();
        }
        remote.shutdown().await.unwrap();
        return;
    }
    let observer = singleton::transport(root, OBSERVER);
    observer.start().await.unwrap();
    assert!(!observer.nodes.contains(names[owner]));
    observer.connect(&members[standby]).await.unwrap();
    let before = advertised(&observer, &members[owner], 0).await;
    assert_eq!(
        observer.missing_direct_connections(&[names[owner]]),
        [names[owner]]
    );
    let observed_entry = observer
        .remote_ref(&format!("parrot://{}{PATH}", names[owner]))
        .unwrap();
    let old = decode(
        observed_entry
            .send(Box::new(NPut("initial".into(), "7".into())))
            .await
            .unwrap(),
    );
    assert_eq!(old.1, 7);
    assert!(observer
        .missing_direct_connections(&[names[owner]])
        .is_empty());
    processes[standby].cmd("local").await;
    for _ in 0..2 {
        assert_eq!(
            processes[standby].line("LOCAL").await,
            format!("LOCAL {}:7", old.0)
        );
    }
    for (i, p) in processes.iter_mut().enumerate() {
        p.cmd("status").await;
        assert_eq!(
            p.line("COUNTS").await,
            format!("COUNTS {} 0", usize::from(i == owner))
        );
    }
    let killed = Instant::now();
    processes[owner].child.kill().await.unwrap();
    let next = tokio::time::timeout_at(killed + Duration::from_secs(13), async {
        loop {
            if let Ok((e, value)) = read(&entry).await {
                assert!(e > old.0);
                assert_eq!(value, 7);
                break;
            }
            tokio::time::sleep(Duration::from_millis(35)).await;
        }
        // No retry of a business mutation across an uncertain response.
        decode(
            entry
                .send(Box::new(NPut("successor".into(), "3".into())))
                .await
                .unwrap(),
        )
    })
    .await
    .expect("first successor credit missed the 13-second business deadline");
    let elapsed = killed.elapsed();
    assert_eq!(next.1, 10);
    let stale = remote
        .remote_ref(&format!(
            "parrot://{}/_singletons/counter/{}",
            names[standby], initial.generation
        ))
        .unwrap();
    let rejection = stale
        .send(Box::new(NPut("stale".into(), "10000".into())))
        .await
        .unwrap_err();
    assert!(
        rejection
            .to_string()
            .contains("stale singleton destination"),
        "{rejection}"
    );
    let final_view = authority.read_value(PATH, WAIT).await.unwrap();
    assert!(
        matches!(final_view,OwnershipStatus::Applied{outcome:OwnershipOutcome::ValueObserved{ownership:Some(r),value:Some(v)},..} if r.holder.as_deref()==Some(names[standby]) && r.generation>=next.0 && v.value.as_ref()==10_u64.to_be_bytes())
    );
    eprintln!("business owner={} epoch={} ingress={} successor_epoch={} sigkill_to_credit_ms={} restored=7 balance=10 stale=rejected",names[owner],old.0,names[standby],next.0,elapsed.as_millis());
    tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            if observer
                .membership
                .lock()
                .await
                .members
                .get(names[owner])
                .is_some_and(|peer| peer.status == MemberStatus::Dead)
                && observer.nodes.endpoint(names[owner]).is_none()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("dead owner retained its discovered route");
    assert!(read(&observed_entry).await.is_err());
    let reserved = ports[2].take().unwrap();
    let restarted = NodeAddr::tcp(names[owner], reserved.local_addr().unwrap());
    assert_ne!(restarted.addr, members[owner].addr);
    let cfg = host_config(root, &restarted);
    let mut new_addresses = addresses.clone();
    new_addresses[owner] = format!("tcp://{}@{}", restarted.node_id, restarted.addr);
    drop(reserved);
    processes[owner] = Business::start(&cfg, &new_addresses, &directory, false).await;
    processes[owner].cmd("local").await;
    for _ in 0..2 {
        assert_eq!(
            processes[owner].line("LOCAL").await,
            format!("LOCAL {}:10", next.0)
        );
    }
    let after = advertised(&observer, &restarted, before).await;
    assert_eq!(
        observer.missing_direct_connections(&[names[owner]]),
        [names[owner]]
    );
    assert_eq!(read(&observed_entry).await.unwrap(), next);
    assert!(observer
        .missing_direct_connections(&[names[owner]])
        .is_empty());
    eprintln!("swim owner={} old={} incarnation={} dead=withdrawn new={} incarnation={} balance={} direct=restored", names[owner], members[owner].addr, before, restarted.addr, after, next.1);
    processes[owner].cmd("status").await;
    assert_eq!(processes[owner].line("COUNTS").await, "COUNTS 0 0");
    processes[standby].cmd("delay").await;
    processes[standby].line("HANDLER_WAITING").await;
    partitions[standby].send(true).unwrap();
    let healed_epoch = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let OwnershipStatus::Applied {
                outcome: OwnershipOutcome::Observed(Some(r)),
                ..
            } = authority.observe(PATH, WAIT).await.unwrap()
            {
                if r.holder.as_deref() == Some(names[owner]) && r.generation > next.0 {
                    if let Ok((e, value)) = read(&observed_entry).await {
                        assert!(e > next.0);
                        assert_eq!(value, 10);
                        break e;
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("healthy business candidate did not take over in partition");
    let final_write = observed_entry
        .send(Box::new(NPut("partition".into(), "2".into())))
        .await
        .unwrap();
    assert_eq!(decode(final_write), (healed_epoch, 12));
    partitions[standby].send(false).unwrap();
    processes[standby].cmd("resume").await;
    let delayed = processes[standby].line("DELAYED").await;
    assert!(
        delayed.contains("singleton lease lost"),
        "old handler returned: {delayed}"
    );
    tokio::time::timeout(WAIT, async {
        loop {
            processes[standby].cmd("status").await;
            if processes[standby].line("COUNTS").await == "COUNTS 1 1" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("superseded actor was not retired");
    assert_eq!(read(&entry).await.unwrap(), (healed_epoch, 12));
    let persisted = authority.read_value(PATH, WAIT).await.unwrap();
    assert!(matches!(persisted, OwnershipStatus::Applied {
        outcome: OwnershipOutcome::ValueObserved { ownership: Some(r), value: Some(v) }, ..
    } if r.holder.as_deref() == Some(names[owner]) && v.value.as_ref() == 12_u64.to_be_bytes()));
    eprintln!("partition successor_epoch={healed_epoch} balance=12 delayed_write=rejected stale_reply=rejected retired=1");
    observer.shutdown().await.unwrap();
    for process in &mut processes {
        process.cmd("stop").await;
        assert!(tokio::time::timeout(WAIT, process.child.wait())
            .await
            .unwrap()
            .unwrap()
            .success());
    }
    for voter in &mut voters {
        voter.kill().await.unwrap();
    }
    remote.shutdown().await.unwrap();
}
