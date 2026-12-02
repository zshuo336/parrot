// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_remote::durable::{DurableOutbox, OutboxConfig};
use sqlx::PgPool;
use std::{net::SocketAddr, sync::atomic::AtomicBool};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[path = "postgres_crash.rs"]
mod crash;
#[path = "shared_postgres.rs"]
mod shared;

// Each invocation starts with an empty database. The scenarios can run in
// either order; their temporary DDL must not block each other's transactions.
static DATABASE_TEST: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static SCHEMA: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();

async fn database() -> PgPool {
    let db = PgPool::connect(&std::env::var("PARROT_TEST_PG_ADMIN").unwrap())
        .await
        .unwrap();
    SCHEMA
        .get_or_init(|| async {
            sqlx::raw_sql(include_str!(
                "../../../../deploy/postgres-inbox/001_inbox.sql"
            ))
            .execute(&db)
            .await
            .unwrap();
            sqlx::raw_sql(include_str!(
                "../../../../deploy/postgres-inbox/credit-example.sql"
            ))
            .execute(&db)
            .await
            .unwrap();
        })
        .await;
    db
}

async fn register(db: &PgPool, node: &str, path: &str) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO parrot_inbox.mailbox (receiver,path) VALUES
        (convert_to($1,'UTF8'),convert_to($2,'UTF8')) RETURNING id",
    )
    .bind(node)
    .bind(path)
    .fetch_one(db)
    .await
    .unwrap()
}

// PostgreSQL is the independent observer. TLS messages remain opaque to this relay.
async fn forward(
    listener: tokio::net::TcpListener,
    destination: tokio::sync::watch::Receiver<SocketAddr>,
    muted: Arc<AtomicBool>,
) {
    let mut streams = tokio::task::JoinSet::new();
    while let Ok((client, _)) = listener.accept().await {
        while streams.try_join_next().is_some() {}
        let muted = muted.clone();
        let target = *destination.borrow();
        streams.spawn(async move {
            let peer = tokio::net::TcpStream::connect(target).await?;
            let (mut from_client, mut to_client) = client.into_split();
            let (mut from_peer, mut to_peer) = peer.into_split();
            let replies = async {
                let mut buf = [0u8; 8192];
                loop {
                    let n = from_peer.read(&mut buf).await?;
                    if n == 0 {
                        return Ok::<(), std::io::Error>(());
                    }
                    if !muted.load(Ordering::SeqCst) {
                        to_client.write_all(&buf[..n]).await?;
                    }
                }
            };
            tokio::select! {
                result = tokio::io::copy(&mut from_client, &mut to_peer) => result.map(|_| ()),
                result = replies => result,
            }
        });
    }
}

async fn state(db: &PgPool) -> (String, i64, String) {
    sqlx::query_as("SELECT b.total::text, b.commits, s.through::text FROM parrot_business.balance b
        JOIN parrot_inbox.stream s ON b.mailbox=s.mailbox WHERE s.source='writer.test' AND s.session='orders'")
        .fetch_one(db).await.unwrap()
}

#[tokio::test]
#[ignore = "requires an empty PostgreSQL 17 database; see deploy/postgres-inbox/README.md"]
async fn stock_host_commits_before_receipt_and_replays_lost_ack_without_double_credit() {
    let _fixture = DATABASE_TEST.lock().await;
    let db = database().await;
    let mailbox = register(&db, "warehouse.test", "/user/orders").await;
    sqlx::query(&format!("ALTER TABLE parrot_business.balance ADD CONSTRAINT initial_cap CHECK (mailbox <> {mailbox} OR total <= 7)"))
    .execute(&db)
    .await
    .unwrap();
    let scratch = Scratch::new();
    let wal = Scratch::new();
    let ca = pki::Pki::new();
    let mut m: AppManifest =
        toml::from_str(include_str!("../../examples/postgres-inbox.app.toml")).unwrap();
    m.components[0]
        .config
        .as_mut()
        .unwrap()
        .insert("mailbox".into(), mailbox.into());
    provision(
        &scratch,
        &mut m,
        "warehouse.test",
        ca.node("warehouse.test"),
    );
    let (mut app, target) = launch_cli(&scratch, &m).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay_addr = listener.local_addr().unwrap();
    let muted = Arc::new(AtomicBool::new(false));
    let (switch, destination) = tokio::sync::watch::channel(target);
    let relay = tokio::spawn(forward(listener, destination, muted.clone()));
    let sender_config =
        RemoteConfig::tcp("writer.test", None).with_mtls(ca.node("writer.test"), []);
    let addr = NodeAddr::tcp("warehouse.test", relay_addr);
    let start = || async {
        let sender = RemoteActorSystem::new(sender_config.clone(), Arc::new(Empty)).unwrap();
        sender.start().await.unwrap();
        let out = DurableOutbox::open(
            &wal.0,
            &sender,
            addr.clone(),
            "/user/orders",
            "orders",
            OutboxConfig {
                transactional: true,
                retry_min: Duration::from_millis(30),
                retry_max: Duration::from_millis(100),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        (sender, out)
    };
    let (sender, mut out) = start().await;
    let h = out.handle();
    let deadline = Duration::from_secs(15);
    assert_eq!(h.enqueue("example.credit.v1", b"7").await.unwrap(), 1);
    tokio::time::timeout(deadline, h.wait_acked(1))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state(&db).await, ("7".into(), 1, "1".into()));
    assert_eq!(h.enqueue("example.credit.v1", b"10").await.unwrap(), 2);
    tokio::time::timeout(deadline, async {
        while !h.status().last_error.is_some_and(|s| s.contains("23514")) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("business rejection must reach the sender");
    assert_eq!(state(&db).await, ("7".into(), 1, "1".into()));
    muted.store(true, Ordering::SeqCst);
    sqlx::query("ALTER TABLE parrot_business.balance DROP CONSTRAINT initial_cap")
        .execute(&db)
        .await
        .unwrap();
    tokio::time::timeout(deadline, async {
        while state(&db).await != ("17".into(), 2, "2".into()) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("database commit while return path is muted");
    assert_eq!((h.status().last_acked, h.status().pending), (1, 1));
    out.close().await.unwrap();
    sender.shutdown().await.unwrap();
    muted.store(false, Ordering::SeqCst);
    let (sender, mut out) = start().await;
    let h = out.handle();
    tokio::time::timeout(deadline, h.wait_acked(2))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state(&db).await, ("17".into(), 2, "2".into()));
    assert_eq!(h.enqueue("example.credit.v1", b"5").await.unwrap(), 3);
    tokio::time::timeout(deadline, h.wait_acked(3))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state(&db).await, ("22".into(), 3, "3".into()));
    assert_eq!((h.status().last_acked, h.status().pending), (3, 0));
    let epoch: i64 = sqlx::query_scalar("SELECT parrot_inbox.promote($1,1)")
        .bind(mailbox)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(epoch, 2);
    assert_eq!(h.enqueue("example.credit.v1", b"9").await.unwrap(), 4);
    tokio::time::timeout(deadline, async {
        while !h.status().last_error.is_some_and(|s| s.contains("55000")) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the still running old host must report its stale generation");
    assert_eq!(state(&db).await, ("22".into(), 3, "3".into()));
    assert_eq!((h.status().last_acked, h.status().pending), (3, 1));
    out.close().await.unwrap();
    sender.shutdown().await.unwrap();
    m.components[0]
        .config
        .as_mut()
        .unwrap()
        .insert("epoch".into(), epoch.into());
    let (mut successor, new_target) = launch_cli(&scratch, &m).await;
    switch.send_replace(new_target);
    let (sender, mut out) = start().await;
    let h = out.handle();
    tokio::time::timeout(deadline, h.wait_acked(4))
        .await
        .unwrap()
        .unwrap();
    let persisted = state(&db).await;
    let confirmed = h.status();
    eprintln!(
        "PG_INBOX total={} commits={} through={} sender_ack={} pending={} epoch={epoch}",
        persisted.0, persisted.1, persisted.2, confirmed.last_acked, confirmed.pending
    );
    assert_eq!(persisted, ("31".into(), 4, "4".into()));
    assert_eq!((confirmed.last_acked, confirmed.pending), (4, 0));
    out.close().await.unwrap();
    sender.shutdown().await.unwrap();
    stop(&mut successor).await;
    stop(&mut app).await;
    relay.abort();
    assert!(relay.await.unwrap_err().is_cancelled());
    db.close().await;
}
