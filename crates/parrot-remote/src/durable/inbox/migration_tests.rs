// SPDX-License-Identifier: AGPL-3.0-only
use super::*;

fn schema() -> InboxStateMigration {
    InboxStateMigration {
        validate: |s| {
            s.starts_with(b"v2:")
                .then_some(())
                .ok_or("expected v2".into())
        },
        convert: |s| {
            Ok([
                b"v2:".as_slice(),
                s.strip_prefix(b"v1:").ok_or("expected v1")?,
            ]
            .concat()
            .into())
        },
    }
}

#[tokio::test]
async fn incompatible_pending_message_must_finish_under_its_old_handler() {
    let dir = tempfile::tempdir().unwrap();
    let limits = InboxLimits::default();
    let msg = DurableEnvelope {
        source: "writer".into(),
        session: "first".into(),
        sequence: 1,
        receiver: "node".into(),
        path: "/user/orders".into(),
        type_key: "append".into(),
        payload: Bytes::from_static(b"A"),
    };
    let (store, pending) = Store::open(
        dir.path().into(),
        "node".into(),
        msg.path.clone(),
        Some(Bytes::from_static(b"v1:")),
        limits,
    )
    .unwrap();
    assert!(pending.is_none());
    store
        .write(&store.saved, snapshot::Write::Accept(&msg))
        .unwrap();
    drop(store);
    let path = dir.path().join("inbox.state");
    let before = std::fs::read(&path).unwrap();
    assert!(
        matches!(schema().migrate_existing(dir.path(),"node",&msg.path,limits), Err(InboxError::Invalid(e)) if e.contains("admitted message"))
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
    let err = TransactionalInbox::open_with_migration(
        dir.path(),
        "node",
        &msg.path,
        Bytes::from_static(b"v2:"),
        limits,
        Some(schema()),
        |_, _| panic!("new handler must not apply old pending input"),
    )
    .await
    .err()
    .unwrap();
    assert!(matches!(err, InboxError::Invalid(e) if e.contains("admitted message")));
    assert_eq!(std::fs::read(&path).unwrap(), before);
    let mut old = TransactionalInbox::open(
        dir.path(),
        "node",
        &msg.path,
        Bytes::from_static(b"v1:"),
        limits,
        |state, message| Ok([state, &message.payload].concat().into()),
    )
    .await
    .unwrap();
    assert_eq!(&old.handle().snapshot().state[..], b"v1:A");
    old.close().await.unwrap();
    let mut new = TransactionalInbox::open_with_migration(
        dir.path(),
        "node",
        &msg.path,
        Bytes::from_static(b"v2:"),
        limits,
        Some(schema()),
        |_, _| panic!("replay must deduplicate"),
    )
    .await
    .unwrap();
    new.handle().apply(msg).await.unwrap();
    let view = new.handle().snapshot();
    assert_eq!((&view.state[..], view.revision), (&b"v2:A"[..], 1));
    new.close().await.unwrap();
}

#[test]
fn rejected_invalid_or_oversized_conversion_preserves_the_committed_file() {
    let dir = tempfile::tempdir().unwrap();
    let limits = InboxLimits {
        max_state_bytes: 32,
        ..Default::default()
    };
    let (mut store, _) = Store::open(
        dir.path().into(),
        "node".into(),
        "/orders".into(),
        Some(Bytes::from_static(b"v1:old")),
        limits,
    )
    .unwrap();
    let path = dir.path().join("inbox.state");
    let before = std::fs::read(&path).unwrap();
    for convert in [
        (|_: &[u8]| Err("unsupported".into())) as fn(&[u8]) -> Result<Bytes, String>,
        |_| Ok(Bytes::from_static(b"bad format")),
        |_| Ok(Bytes::from(vec![1; 33])),
    ] {
        assert!(store
            .migrate_state(
                InboxStateMigration {
                    convert,
                    ..schema()
                },
                false
            )
            .is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(&store.saved.state[..], b"v1:old");
    }
}

#[test]
fn transfer_resumes_installed_but_unpublished_state_and_preserves_retired_streams() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let limits = InboxLimits::default();
    let (mut store, _) = Store::open(
        src.path().into(),
        "node".into(),
        "/orders".into(),
        Some(Bytes::from_static(b"v1:old")),
        limits,
    )
    .unwrap();
    let stream = ("writer".to_owned(), "first".to_owned());
    store.saved.streams.insert(stream.clone(), 1);
    store.saved.revision = 1;
    store
        .retire(&[StreamRetirement {
            source: stream.0.clone(),
            session: stream.1.clone(),
            through: 1,
        }])
        .unwrap();
    let revision = store.saved.revision;
    drop(store);

    let id = transfer::prepare(dst.path()).unwrap();
    let lock = dst.path().join(".parrot-inbox.lock");
    let marker = std::fs::read(&lock).unwrap();
    let (sealed, receipt) = transfer::seal(src.path(), id, "node", "/orders", limits).unwrap();
    let accept = |schema| {
        transfer::receive(
            dst.path(),
            &sealed,
            &receipt,
            "node",
            "/orders",
            schema,
            limits,
        )
    };
    let reject = InboxStateMigration {
        validate: |_| Err("unsupported target".into()),
        convert: |_| Err("unsupported target".into()),
    };
    assert!(accept(reject).is_err());
    let main = dst.path().join("inbox.state");
    assert!(!main.exists());
    assert_eq!(std::fs::read(&lock).unwrap(), marker);
    assert_eq!(accept(schema()).unwrap(), revision);
    let expected = std::fs::read(&main).unwrap();
    // Reconstruct the two durable boundaries before clearing the preparation marker.
    std::fs::write(&lock, &marker).unwrap();
    std::fs::remove_file(&main).unwrap();
    assert_eq!(accept(schema()).unwrap(), revision);
    assert_eq!(std::fs::read(&main).unwrap(), expected);
    std::fs::write(&lock, &marker).unwrap();
    assert_eq!(accept(schema()).unwrap(), revision);
    assert!(accept(reject).is_err());
    assert_eq!(std::fs::read(&main).unwrap(), expected);
    let (restored, _) = Store::open(
        dst.path().into(),
        "node".into(),
        "/orders".into(),
        None,
        limits,
    )
    .unwrap();
    assert_eq!(&restored.saved.state[..], b"v2:old");
    assert_eq!(restored.saved.retired.get(&stream), Some(&1));
}
