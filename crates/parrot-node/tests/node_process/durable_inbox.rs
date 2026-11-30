// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_node::NInc;
use parrot_remote::{
    durable::{DurableOutbox, InboxLimits, OutboxConfig, TransactionalInbox},
    NodeAddr, RemoteActorSystem, RemoteConfig,
};
use std::{net::SocketAddr, path::Path, sync::Arc};

const ROUTE: &str = "/user/durable-counter";
const KEY: &str = "bin:deploy::NInc#v1";

#[tokio::test]
async fn embedded_node_owns_only_its_bound_paths_and_releases_workers_on_shutdown() {
    use parrot_node::{configuration::NodeSettings, runtime::RunningNode, HostOptions};
    let f = Fixture::new();
    let file = f.config("[remote.node]\nnode_id='embedded-receiver'\nscheme='mem'\n");
    let settings = NodeSettings::from_environment(|key| match key {
        "PARROT_CONFIG" => Some(file.clone().into_os_string()),
        "PARROT_ACTORS" => Some("".into()),
        _ => None,
    })
    .unwrap();
    async fn open(dir: PathBuf, node: &str, route: &str) -> TransactionalInbox {
        TransactionalInbox::open(
            dir,
            node,
            route,
            bytes::Bytes::new(),
            InboxLimits::default(),
            |_, m| Ok(m.payload.clone()),
        )
        .await
        .unwrap()
    }
    let id = "embedded-receiver";
    for (other_id, other_path) in [(id, "/a"), ("different-node", "/b")] {
        let a = open(f.0.join("a"), id, "/a").await;
        let b = open(f.0.join(other_id), other_id, other_path).await;
        let retained = [a.handle(), b.handle()];
        let failed =
            RunningNode::start_with_inboxes(&settings, &HostOptions::default(), None, vec![a, b])
                .await;
        assert!(failed.is_err());
        assert!(retained.iter().all(|h| h.snapshot().closed));
    }
    let a = open(f.0.join("a"), id, "/a").await;
    let b = open(f.0.join("b"), id, "/b").await;
    let retained = [a.handle(), b.handle()];
    let node =
        RunningNode::start_with_inboxes(&settings, &HostOptions::default(), None, vec![a, b])
            .await
            .unwrap();
    let source =
        RemoteActorSystem::new(RemoteConfig::mem("embedded-source"), Arc::new(EmptyLookup))
            .unwrap();
    source.start().await.unwrap();
    for (i, route) in ["/a", "/b"].into_iter().enumerate() {
        let mut out = DurableOutbox::open(
            f.0.join(format!("sender-{i}")),
            &source,
            NodeAddr::mem(id),
            route,
            "same-session",
            OutboxConfig {
                transactional: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(
            out.handle().enqueue(KEY, route.as_bytes()).await.unwrap(),
            1
        );
        acknowledged(&out, 1).await;
        assert_eq!(retained[i].snapshot().state.as_ref(), route.as_bytes());
        out.close().await.unwrap();
    }
    node.shutdown().await.unwrap();
    assert!(retained.iter().all(|h| h.snapshot().closed));
    let mut reopened = open(f.0.join("a"), id, "/a").await;
    assert_eq!(reopened.handle().snapshot().revision, 1);
    reopened.close().await.unwrap();
    source.shutdown().await.unwrap();
}

async fn open_outbox(
    dir: &Path,
    source: &Arc<RemoteActorSystem>,
    addr: SocketAddr,
) -> DurableOutbox {
    DurableOutbox::open(
        dir,
        source,
        NodeAddr::tcp("store.test", addr),
        ROUTE,
        "orders",
        OutboxConfig {
            transactional: true,
            retry_min: Duration::from_millis(10),
            retry_max: Duration::from_millis(100),
            ..Default::default()
        },
    )
    .await
    .unwrap()
}

async fn acknowledged(outbox: &DurableOutbox, last: u64) {
    let handle = outbox.handle();
    tokio::time::timeout(Duration::from_secs(10), async {
        while handle.status().last_acked != last {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("waiting for {last}: {:?}", handle.status()));
    assert_eq!(handle.status().pending, 0);
}

fn mtls(f: &Fixture) -> (PathBuf, parrot_remote::tls::TlsConfig) {
    let (ca, issuer) = certificate_authority(f);
    node_credentials(f, &ca, &issuer, "store.test", 1);
    let identity = node_credentials(f, &ca, &issuer, "orders.test", 2);
    let file = f.config(
        r#"
[remote.node]
node_id = "store.test"
[remote.security]
mode = "mtls"
cert_path = "store.test.crt"
key_path = "store.test.key"
ca_path = "ca.pem"
[remote.security.actor_acl]
"/user/durable-counter" = ["orders.test"]
"#,
    );
    (file, identity)
}

#[tokio::test]
async fn packaged_inbox_replays_offline_wal_and_commits_each_sequence_once_after_restart() {
    let f = Fixture::new();
    let (file, identity) = mtls(&f);
    let state = f.0.join("inbox");
    let launch = |addr: &str| {
        f.command()
            .env("PARROT_CONFIG", &file)
            .env("PARROT_BIND", addr)
            .env("PARROT_DURABLE_COUNTER_DIR", &state)
            .spawn()
            .unwrap()
    };
    let mut target = launch("127.0.0.1:0");
    let address = exited_or_ready(&mut target).await.unwrap();
    let addr: SocketAddr = address.parse().unwrap();
    target.kill().await.unwrap();
    finish(&mut target).await;

    let source = RemoteActorSystem::new(
        RemoteConfig::tcp("orders.test", None).with_mtls(identity, []),
        Arc::new(EmptyLookup),
    )
    .unwrap();
    source.start().await.unwrap();
    let dir = f.0.join("outbox");
    let replay = f.0.join("unacknowledged");
    let mut outbox = open_outbox(&dir, &source, addr).await;
    let encode = |n| parrot_api::message::serde_remote_serialize(&NInc(n)).unwrap();
    for (seq, n) in [(1, 7), (2, 10)] {
        assert_eq!(outbox.handle().enqueue(KEY, &encode(n)).await.unwrap(), seq);
    }
    assert_eq!(outbox.handle().status().last_acked, 0);
    outbox.close().await.unwrap();
    std::fs::create_dir(&replay).unwrap();
    for entry in std::fs::read_dir(&dir).unwrap() {
        let entry = entry.unwrap();
        std::fs::copy(entry.path(), replay.join(entry.file_name())).unwrap();
    }
    let mut target = launch(&address);
    assert_eq!(exited_or_ready(&mut target).await.unwrap(), address);
    let mut outbox = open_outbox(&dir, &source, addr).await;
    acknowledged(&outbox, 2).await;
    outbox.close().await.unwrap();
    target.kill().await.unwrap();
    finish(&mut target).await;

    let mut target = launch(&address);
    assert_eq!(exited_or_ready(&mut target).await.unwrap(), address);
    let mut outbox = open_outbox(&replay, &source, addr).await;
    acknowledged(&outbox, 2).await;
    assert_eq!(outbox.handle().enqueue(KEY, &encode(5)).await.unwrap(), 3);
    acknowledged(&outbox, 3).await;
    outbox.close().await.unwrap();
    source.shutdown().await.unwrap();
    target.kill().await.unwrap();
    finish(&mut target).await;
    let mut recovered = TransactionalInbox::open(
        &state,
        "store.test",
        ROUTE,
        bytes::Bytes::new(),
        InboxLimits::default(),
        |_, _| Err("read only".into()),
    )
    .await
    .unwrap();
    let view = recovered.handle().snapshot();
    assert_eq!((view.revision, view.streams), (3, 1));
    assert_eq!(view.state.as_ref(), 22u64.to_le_bytes());
    recovered.close().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn packaged_node_finishes_a_killed_receivers_admission_with_the_sender_offline() {
    use parrot_node::{configuration::NodeSettings, runtime::RunningNode, HostOptions};
    use std::os::unix::process::ExitStatusExt;
    const CHILD: &str = "PARROT_TEST_STALLED_INBOX";
    if let Some(directory) = std::env::var_os(CHILD) {
        let directory = PathBuf::from(directory);
        let marker = directory.join("entered");
        let inbox = TransactionalInbox::open(
            directory.join("inbox"),
            "store.test",
            ROUTE,
            0u64.to_le_bytes().to_vec().into(),
            InboxLimits::default(),
            move |_, _| {
                std::fs::write(&marker, b"before commit").unwrap();
                loop {
                    std::thread::park();
                }
            },
        )
        .await
        .unwrap();
        let node = RunningNode::start_with_inboxes(
            &NodeSettings::load().unwrap(),
            &HostOptions::default(),
            None,
            vec![inbox],
        )
        .await
        .unwrap();
        println!("PARROT_NODE_READY={}", node.remote.local_addr().unwrap());
        std::future::pending::<()>().await;
        return;
    }
    let f = Fixture::new();
    let (file, identity) = mtls(&f);
    let mut target = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "durable_inbox::packaged_node_finishes_a_killed_receivers_admission_with_the_sender_offline", "--nocapture"])
        .env(CHILD, &f.0).env("PARROT_CONFIG", &file).env("PARROT_BIND", "127.0.0.1:0")
        .env("PARROT_ACTORS", "").current_dir(&f.0).stdout(Stdio::piped()).kill_on_drop(true).spawn().unwrap();
    let addr = exited_or_ready(&mut target).await.unwrap().parse().unwrap();
    let source = RemoteActorSystem::new(
        RemoteConfig::tcp("orders.test", None).with_mtls(identity, []),
        Arc::new(EmptyLookup),
    )
    .unwrap();
    source.start().await.unwrap();
    let sender_dir = f.0.join("outbox");
    let mut outbox = open_outbox(&sender_dir, &source, addr).await;
    let delta = parrot_api::message::serde_remote_serialize(&NInc(37)).unwrap();
    assert_eq!(outbox.handle().enqueue(KEY, &delta).await.unwrap(), 1);
    tokio::time::timeout(Duration::from_secs(10), async {
        while !f.0.join("entered").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(outbox.handle().status().last_acked, 0);
    outbox.close().await.unwrap();
    source.shutdown().await.unwrap();
    std::fs::remove_dir_all(sender_dir).unwrap();
    target.kill().await.unwrap();
    assert_eq!(finish(&mut target).await.signal(), Some(9));

    let state = f.0.join("inbox");
    let mut restarted = f
        .command()
        .env("PARROT_CONFIG", file)
        .env("PARROT_DURABLE_COUNTER_DIR", &state)
        .spawn()
        .unwrap();
    exited_or_ready(&mut restarted)
        .await
        .expect("receiver replay before READY");
    restarted.kill().await.unwrap();
    assert_eq!(finish(&mut restarted).await.signal(), Some(9));
    let mut owner = TransactionalInbox::open(
        &state,
        "store.test",
        ROUTE,
        bytes::Bytes::new(),
        InboxLimits::default(),
        |_, _| Err("already committed before READY".into()),
    )
    .await
    .unwrap();
    let view = owner.handle().snapshot();
    assert_eq!((view.revision, view.streams), (1, 1));
    assert_eq!(view.state.as_ref(), 37u64.to_le_bytes());
    owner.close().await.unwrap();
}
