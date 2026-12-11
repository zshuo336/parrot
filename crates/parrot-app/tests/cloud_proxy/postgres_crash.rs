// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_remote::durable::OutboxHandle;
use sqlx::{Postgres, Transaction};
use std::os::unix::process::ExitStatusExt;

const BUSINESS: i64 = 7401;
const COMMIT: i64 = 7402;
const DEADLINE: Duration = Duration::from_secs(15);

async fn gate(db: &PgPool, key: i64) -> Transaction<'_, Postgres> {
    let mut lock = db.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(key)
        .execute(&mut *lock)
        .await
        .unwrap();
    lock
}

async fn waiting(db: &PgPool, key: i64, count: usize) -> Vec<i32> {
    tokio::time::timeout(DEADLINE, async {
        loop {
            let rows: Vec<(i32, String)> = sqlx::query_as(
                "SELECT a.pid,a.query FROM pg_locks l JOIN pg_stat_activity a ON a.pid=l.pid
                 WHERE a.datname=current_database() AND a.usename='parrot_credit_worker'
                 AND l.locktype='advisory' AND NOT l.granted AND l.classid=0 AND l.objid::bigint=$1")
                .bind(key).fetch_all(db).await.unwrap();
            if rows.len()==count {
                for (_,query) in &rows {
                    if key==COMMIT { assert_eq!(query.trim_end_matches(';'),"COMMIT"); }
                    else { assert!(query.contains("parrot_business.apply_envelope"),"{query}"); }
                }
                return rows.into_iter().map(|(pid,_)|pid).collect();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.expect("transactions did not reach the requested database phase")
}

async fn disconnected(db: &PgPool, pids: Vec<i32>) {
    tokio::time::timeout(DEADLINE, async {
        while sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM pg_stat_activity WHERE pid=ANY($1)",
        )
        .bind(&pids)
        .fetch_one(db)
        .await
        .unwrap()
            != 0
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("killed host still has a transaction");
}

async fn totals(db: &PgPool, mailbox: i64) -> (i64, i64, i64) {
    sqlx::query_as(
        "SELECT coalesce((SELECT total::bigint FROM parrot_business.balance WHERE mailbox=$1),0),
        coalesce((SELECT commits FROM parrot_business.balance WHERE mailbox=$1),0),
        coalesce((SELECT sum(through)::bigint FROM parrot_inbox.stream WHERE mailbox=$1),0)",
    )
    .bind(mailbox)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn kill(host: &mut tokio::process::Child) {
    host.kill().await.unwrap();
    assert_eq!(host.wait().await.unwrap().signal(), Some(libc::SIGKILL));
}

async fn ack(h: &OutboxHandle, seq: u64) {
    tokio::time::timeout(DEADLINE, h.wait_acked(seq))
        .await
        .unwrap()
        .unwrap();
    assert_eq!((h.status().last_acked, h.status().pending), (seq, 0));
}

struct Writer {
    sender: Arc<RemoteActorSystem>,
    out: DurableOutbox,
    _wal: Scratch,
}
impl Writer {
    async fn open(id: usize, ca: &pki::Pki, addr: &NodeAddr) -> Self {
        let name = format!("writer-{id}.test");
        let sender = RemoteActorSystem::new(
            RemoteConfig::tcp(&name, None).with_mtls(ca.node(&name), []),
            Arc::new(Empty),
        )
        .unwrap();
        sender.start().await.unwrap();
        let wal = Scratch::new();
        let out = DurableOutbox::open(
            &wal.0,
            &sender,
            addr.clone(),
            "/user/orders",
            "crash",
            OutboxConfig {
                transactional: true,
                retry_min: Duration::from_millis(30),
                retry_max: Duration::from_millis(100),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        Self {
            sender,
            out,
            _wal: wal,
        }
    }
}

#[tokio::test]
#[ignore = "requires a PostgreSQL 17 test database and two application roles"]
async fn killed_receiver_uncertain_commit_cancelled_wait_and_full_inbox_recover() {
    let _fixture = DATABASE_TEST.lock().await;
    let db = database().await;
    let mailbox = register(&db, "crash.test", "/user/orders").await;
    sqlx::raw_sql(&format!(
        "
        CREATE FUNCTION public.wait_for_inbox_test() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN PERFORM pg_advisory_xact_lock_shared(TG_ARGV[0]::bigint); RETURN NEW; END $$;
        CREATE TRIGGER inbox_before BEFORE INSERT ON parrot_business.balance FOR EACH ROW
          WHEN (NEW.mailbox={mailbox}) EXECUTE FUNCTION public.wait_for_inbox_test('{BUSINESS}');
        CREATE CONSTRAINT TRIGGER inbox_commit AFTER INSERT OR UPDATE ON parrot_business.balance
          DEFERRABLE INITIALLY DEFERRED FOR EACH ROW WHEN (NEW.mailbox={mailbox})
          EXECUTE FUNCTION public.wait_for_inbox_test('{COMMIT}')"
    ))
    .execute(&db)
    .await
    .unwrap();
    let root = Scratch::new();
    let ca = pki::Pki::new();
    let mut m: AppManifest =
        toml::from_str(include_str!("../../examples/postgres-inbox.app.toml")).unwrap();
    provision(&root, &mut m, "crash.test", ca.node("crash.test"));
    m.components[0]
        .config
        .as_mut()
        .unwrap()
        .insert("mailbox".into(), mailbox.into());
    let (mut host, target) = launch_cli(&root, &m).await;
    let (switch, destination) = tokio::sync::watch::channel(target);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = NodeAddr::tcp("crash.test", listener.local_addr().unwrap());
    let muted = Arc::new(AtomicBool::new(false));
    let relay = tokio::spawn(forward(listener, destination, muted.clone()));
    let restart = || async {
        let (child, target) = launch_cli(&root, &m).await;
        switch.send_replace(target);
        child
    };
    let mut writers = Vec::new();
    for id in 0..5 {
        writers.push(Writer::open(id, &ca, &addr).await);
    }
    let h = writers[0].out.handle();
    let kind = "example.credit.v1";
    let lock = gate(&db, BUSINESS).await;
    assert_eq!(h.enqueue(kind, b"7").await.unwrap(), 1);
    let pids = waiting(&db, BUSINESS, 1).await;
    assert_eq!(totals(&db, mailbox).await, (0, 0, 0));
    kill(&mut host).await;
    lock.rollback().await.unwrap();
    disconnected(&db, pids).await;
    assert_eq!(totals(&db, mailbox).await, (0, 0, 0));
    assert_eq!((h.status().last_acked, h.status().pending), (0, 1));
    host = restart().await;
    ack(&h, 1).await;
    assert_eq!(totals(&db, mailbox).await, (7, 1, 1));

    let lock = gate(&db, COMMIT).await;
    assert_eq!(h.enqueue(kind, b"10").await.unwrap(), 2);
    let pids = waiting(&db, COMMIT, 1).await;
    assert_eq!(totals(&db, mailbox).await, (7, 1, 1));
    kill(&mut host).await;
    lock.rollback().await.unwrap();
    disconnected(&db, pids).await;
    let uncertain = totals(&db, mailbox).await;
    assert!(matches!(uncertain, (7, 1, 1) | (17, 2, 2)), "{uncertain:?}");
    assert_eq!((h.status().last_acked, h.status().pending), (1, 1));
    host = restart().await;
    ack(&h, 2).await;
    assert_eq!(totals(&db, mailbox).await, (17, 2, 2));

    muted.store(true, Ordering::SeqCst);
    assert_eq!(h.enqueue(kind, b"5").await.unwrap(), 3);
    tokio::time::timeout(DEADLINE, async {
        while totals(&db, mailbox).await != (22, 3, 3) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("commit must precede the suppressed receipt");
    kill(&mut host).await;
    assert_eq!((h.status().last_acked, h.status().pending), (2, 1));
    muted.store(false, Ordering::SeqCst);
    host = restart().await;
    ack(&h, 3).await;
    kill(&mut host).await;
    host = restart().await;
    assert_eq!(totals(&db, mailbox).await, (22, 3, 3));

    let lock = gate(&db, BUSINESS).await;
    for (i, w) in writers[..4].iter().enumerate() {
        assert_eq!(
            w.out.handle().enqueue(kind, b"1").await.unwrap(),
            if i == 0 { 4 } else { 1 }
        );
    }
    waiting(&db, BUSINESS, 4).await;
    let mut wait = Box::pin(h.wait_acked(4));
    assert!(futures::poll!(wait.as_mut()).is_pending());
    drop(wait);
    let fifth = writers[4].out.handle();
    assert_eq!(fifth.enqueue(kind, b"1").await.unwrap(), 1);
    tokio::time::timeout(DEADLINE, async {
        while !fifth
            .status()
            .last_error
            .is_some_and(|e| e.contains("inbox resource budget exhausted"))
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("fifth request must receive capacity refusal");
    assert_eq!((fifth.status().last_acked, fifth.status().pending), (0, 1));
    assert_eq!(totals(&db, mailbox).await, (22, 3, 3));
    lock.rollback().await.unwrap();
    for (i, w) in writers.iter().enumerate() {
        ack(&w.out.handle(), if i == 0 { 4 } else { 1 }).await;
    }
    let final_state = totals(&db, mailbox).await;
    assert_eq!(final_state, (27, 8, 8));
    let streams: Vec<(String, i64)> = sqlx::query_as(
        "SELECT source,through::bigint FROM parrot_inbox.stream WHERE mailbox=$1 ORDER BY source",
    )
    .bind(mailbox)
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(
        streams,
        (0..5)
            .map(|i| (format!("writer-{i}.test"), if i == 0 { 4 } else { 1 }))
            .collect::<Vec<_>>()
    );
    eprintln!("PG_CRASH business_rollback=0 uncertain={uncertain:?} after_receipt=22 blocked=4 overloaded=1 final={final_state:?} streams={streams:?}");
    for mut w in writers {
        w.out.close().await.unwrap();
        w.sender.shutdown().await.unwrap();
    }
    stop(&mut host).await;
    relay.abort();
    assert!(relay.await.unwrap_err().is_cancelled());
    db.close().await;
}
