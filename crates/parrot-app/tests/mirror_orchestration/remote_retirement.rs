// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_remote::mirror::{WireMirrorOptions, WireMirrorPolicy};
use std::{
    fs,
    io::Write,
    net::SocketAddr,
    path::{Path, PathBuf},
    process::Command,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub(super) const FIXTURE: &str = "PARROT_TEST_MIRROR_LEDGER";
const LIMIT: Duration = Duration::from_secs(12);

async fn wait_file(dir: &Path, name: &str) {
    tokio::time::timeout(LIMIT, async {
        while !dir.join(name).exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("missing target observation: {name}"));
}

struct LedgerEntry {
    work: Work,
    dir: PathBuf,
}
impl Drop for LedgerEntry {
    fn drop(&mut self) {
        fs::write(self.dir.join(format!("settled-{}", self.work.0)), []).unwrap();
    }
}

pub(super) fn decode_work(work: Work) -> Result<BoxedMessage, String> {
    let Some(dir) = std::env::var_os(FIXTURE).map(PathBuf::from) else {
        return Ok(Box::new(work));
    };
    if work.0 == 41 {
        fs::write(dir.join("decoding"), []).unwrap();
        let start = std::time::Instant::now();
        while !dir.join("resume-decoder").exists() {
            if start.elapsed() >= LIMIT {
                return Err("decoder fixture timed out".into());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    Ok(Box::new(LedgerEntry { work, dir }))
}

struct Ledger;
impl Actor for Ledger {
    type Config = EmptyConfig;
    type Context = ThreadContext<Self>;
    fn state(&self) -> ActorState {
        ActorState::Running
    }
    fn receive_message<'a>(
        &'a mut self,
        message: BoxedMessage,
        _: &'a mut Self::Context,
    ) -> BoxedFuture<'a, ActorResult<BoxedMessage>> {
        Box::pin(async move {
            let entry = message.downcast::<LedgerEntry>().unwrap();
            if entry.work.0 == 37 {
                fs::write(entry.dir.join("handling"), []).unwrap();
                wait_file(&entry.dir, "resume-handler").await;
            }
            let mut file = fs::OpenOptions::new()
                .append(true)
                .open(entry.dir.join("ledger"))
                .unwrap();
            writeln!(file, "{}", entry.work.0).unwrap();
            file.sync_data().unwrap();
            Ok(Box::new(()) as BoxedMessage)
        })
    }
}

pub(super) async fn ledger_node() {
    let dir = PathBuf::from(std::env::var_os(FIXTURE).unwrap());
    let peer = std::env::var("PARROT_TEST_MIRROR_PEER").unwrap();
    fs::write(dir.join("ledger"), []).unwrap();
    let engine = ThreadActorSystem::shared(Default::default());
    let target = engine
        .spawn_at(Ledger, "/user/shadow", None, Default::default())
        .await
        .unwrap();
    let mut config = RemoteConfig::tcp("mirror-ledger", Some("127.0.0.1:0".parse().unwrap()));
    config.security = RemoteSecurity::InsecureDevelopment;
    let node = RemoteActorSystem::new(
        config,
        Arc::new(Lookup {
            engine: engine.clone(),
            shadow: None,
        }),
    )
    .unwrap();
    node.start().await.unwrap();
    fs::write(
        dir.join("ready.tmp"),
        node.local_addr().unwrap().to_string(),
    )
    .unwrap();
    fs::rename(dir.join("ready.tmp"), dir.join("ready")).unwrap();
    let link = tokio::time::timeout(LIMIT, async {
        loop {
            if let Some((_, link, _)) = node
                .links_snapshot()
                .await
                .into_iter()
                .find(|(id, _, _)| id == &peer)
            {
                break link;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    fs::write(dir.join("connected"), []).unwrap();
    tokio::select! {
        () = link.closed() => {
            fs::write(dir.join("disconnected"), []).unwrap();
            wait_file(&dir, "finish").await;
        },
        () = wait_file(&dir, "finish") => {},
    }
    node.shutdown().await.unwrap();
    target.stop().await.unwrap();
    engine.shutdown_internal().await.unwrap();
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Interruption {
    Deadline,
    Disconnect,
    InTransit,
}

async fn exercise(case: Interruption) {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let source = Host::new(true, true).await;
    let log = fs::File::create(dir.join("target.log")).unwrap();
    let mut child = ChildOwner(
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "source_process_fixture", "--nocapture"])
            .env(FIXTURE, dir)
            .env("PARROT_TEST_MIRROR_PEER", &source.node.config.node_id)
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap(),
    );
    wait_file(dir, "ready").await;
    let destination: SocketAddr = fs::read_to_string(dir.join("ready"))
        .unwrap()
        .parse()
        .unwrap();
    // Hold opaque TCP bytes until after the source policy has retired. The
    // receiver's budget starts when those bytes reach its request handler.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let relay_dir = dir.to_owned();
    let relay = tokio::spawn(async move {
        let (client, _) = listener.accept().await.unwrap();
        let server = tokio::net::TcpStream::connect(destination).await.unwrap();
        let (mut source_read, mut source_write) = client.into_split();
        let (mut target_read, mut target_write) = server.into_split();
        let forward = async {
            let mut buf = [0; 8192];
            loop {
                let n = source_read.read(&mut buf).await?;
                if n == 0 {
                    return Ok::<(), std::io::Error>(());
                }
                if relay_dir.join("hold-wire").exists() {
                    fs::write(relay_dir.join("in-transit"), [])?;
                    wait_file(&relay_dir, "resume-wire").await;
                }
                target_write.write_all(&buf[..n]).await?;
            }
        };
        tokio::select! { _ = forward => {}, _ = tokio::io::copy(&mut target_read,&mut source_write) => {} }
    });
    source
        .node
        .connect(&NodeAddr::tcp("mirror-ledger", address))
        .await
        .unwrap();
    wait_file(dir, "connected").await;
    let budget = if case == Interruption::Disconnect {
        Duration::from_secs(10)
    } else {
        Duration::from_millis(500)
    };
    let handle = source
        .node
        .register_wire_mirror(
            WireMirrorPolicy::new("/user/primary", "parrot://mirror-ledger/user/shadow"),
            WireMirrorOptions {
                delivery_timeout: budget,
                ..Default::default()
            },
        )
        .unwrap();
    source.send(37).await;
    wait_file(dir, "handling").await;
    tokio::time::timeout(LIMIT, async {
        while handle.stats().delivered != 1 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let value = if case == Interruption::InTransit {
        fs::write(dir.join("hold-wire"), []).unwrap();
        47
    } else {
        41
    };
    source.send(value).await;
    wait_file(
        dir,
        if case == Interruption::InTransit {
            "in-transit"
        } else {
            "decoding"
        },
    )
    .await;
    if case == Interruption::Disconnect {
        let (_, link, _) = source
            .node
            .links_snapshot()
            .await
            .into_iter()
            .find(|(name, _, _)| name == "mirror-ledger")
            .unwrap();
        link.close();
        wait_file(dir, "disconnected").await;
    } else {
        // Start measuring after the independent process or TCP relay reached the gate.
        tokio::time::sleep(budget + Duration::from_millis(50)).await;
    }
    tokio::time::timeout(LIMIT, async {
        while handle.stats().timed_out + handle.stats().failed == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    handle.close();
    handle.wait_closed().await;
    let stats = handle.stats();
    assert_eq!(
        (
            stats.enqueued,
            stats.delivered,
            stats.timed_out + stats.failed
        ),
        (2, 1, 1)
    );
    assert!(fs::read(dir.join("ledger")).unwrap().is_empty());
    fs::write(dir.join("resume-handler"), []).unwrap();
    fs::write(dir.join("resume-decoder"), []).unwrap();
    fs::write(dir.join("resume-wire"), []).unwrap();
    wait_file(dir, "settled-37").await;
    wait_file(dir, &format!("settled-{value}")).await;
    fs::write(dir.join("finish"), []).unwrap();
    let status = tokio::time::timeout(LIMIT, async {
        loop {
            if let Some(status) = child.0.try_wait().unwrap() {
                break status;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(
        status.success(),
        "{}",
        fs::read_to_string(dir.join("target.log")).unwrap()
    );
    let ledger = fs::read_to_string(dir.join("ledger")).unwrap();
    eprintln!(
        "mirror case={case:?} target_pid={} source={stats:?} retired_ledger={ledger:?}",
        child.0.id()
    );
    let expected = if case == Interruption::InTransit {
        "37\n47\n"
    } else {
        "37\n"
    };
    assert_eq!(
        ledger, expected,
        "business state after target retirement, {case:?}"
    );
    source.close().await;
    relay.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn receiver_deadline_after_synchronous_decode() {
    exercise(Interruption::Deadline).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn receiver_observes_disconnect_during_decode() {
    exercise(Interruption::Disconnect).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn in_transit_shadow_can_arrive_after_source_retirement() {
    exercise(Interruption::InTransit).await;
}
