// SPDX-License-Identifier: AGPL-3.0-only
use super::{Bytes, DurableEnvelope, InboxLimits, Scratch, TransactionalInbox};
use parrot_remote::durable::StreamRetirement;
use serde_json::Value;
use std::{fs, path::Path, time::Duration};
use tokio::process::Command;

fn delivery(session: &str, amount: u8) -> DurableEnvelope {
    DurableEnvelope {
        source: "source".into(),
        session: session.into(),
        sequence: 1,
        receiver: "node".into(),
        path: "/user/orders".into(),
        type_key: "add".into(),
        payload: vec![amount].into(),
    }
}

async fn inspect(
    dir: &Path,
    node: &str,
    source: &str,
    session: &str,
    seq: u64,
) -> Result<Value, String> {
    let output = tokio::time::timeout(
        Duration::from_secs(10),
        Command::new(env!("CARGO_BIN_EXE_parrot-app"))
            .kill_on_drop(true)
            .arg("inspect-inbox")
            .arg("--directory")
            .arg(dir)
            .args([
                "--receiver",
                node,
                "--path",
                "/user/orders",
                "--source",
                source,
                "--session",
                session,
                "--sequence",
                &seq.to_string(),
            ])
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    if !output.status.success() {
        return Err(String::from_utf8(output.stderr).unwrap());
    }
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["source"], source);
    assert_eq!(result["session"], session);
    assert_eq!(result["sequence"], seq);
    Ok(result["inspection"].clone())
}

#[tokio::test]
async fn inspect_committed_and_pending_after_process_death() {
    const ENV: &str = "PARROT_TEST_INSPECT_INBOX_CHILD";
    const TEST: &str = "inbox_inspection::inspect_committed_and_pending_after_process_death";
    if let Some(path) = std::env::var_os(ENV) {
        let dir = std::path::PathBuf::from(path);
        let marker = dir.join("handling");
        let owner = TransactionalInbox::open(
            &dir,
            "node",
            "/user/orders",
            Bytes::from_static(&[0]),
            InboxLimits::default(),
            move |state, message| {
                if message.session == "pending" {
                    fs::write(&marker, []).unwrap();
                    loop {
                        std::thread::park();
                    }
                }
                Ok(vec![state[0] + message.payload[0]].into())
            },
        )
        .await
        .unwrap();
        let handle = owner.handle();
        handle.apply(delivery("retired", 37)).await.unwrap();
        handle
            .retire_streams(&[StreamRetirement {
                source: "source".into(),
                session: "retired".into(),
                through: 1,
            }])
            .await
            .unwrap();
        handle.apply(delivery("pending", 41)).await.unwrap();
        panic!("blocked transition returned");
    }
    let tmp = Scratch::new();
    let dir = &tmp.0;
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", TEST])
        .env(ENV, dir)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        while !dir.join("handling").exists() {
            assert!(child.try_wait().unwrap().is_none());
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let query = |session, seq| inspect(dir, "node", "source", session, seq);
    assert!(query("pending", 1)
        .await
        .unwrap_err()
        .contains("inbox owner lock"));
    child.kill().await.unwrap();
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(child.wait().await.unwrap().signal(), Some(9));
    let main = dir.join("inbox.state");
    let snapshot = fs::read(&main).unwrap();
    let committed = query("retired", 1).await.unwrap();
    let pending = query("pending", 1).await.unwrap();
    eprintln!("after target exit: committed={committed}, pending={pending}");
    assert_eq!(
        committed,
        serde_json::json!({"outcome":"committed","revision":1,"committed_through":1,"stream_retired":true})
    );
    assert_eq!(
        pending,
        serde_json::json!({"outcome":"pending","revision":1,"committed_through":0,"stream_retired":false})
    );
    assert_eq!(query("retired", 2).await.unwrap()["outcome"], "unrecorded");
    assert_eq!(
        inspect(dir, "node", "other", "pending", 1).await.unwrap()["outcome"],
        "unrecorded"
    );
    assert!(inspect(dir, "wrong", "source", "retired", 1)
        .await
        .unwrap_err()
        .contains("binding mismatch"));
    assert_eq!(fs::read(&main).unwrap(), snapshot);

    let mut owner = TransactionalInbox::open(
        dir,
        "node",
        "/user/orders",
        Bytes::new(),
        InboxLimits::default(),
        |state, message| Ok(vec![state[0] + message.payload[0]].into()),
    )
    .await
    .unwrap();
    owner.handle().apply(delivery("pending", 41)).await.unwrap();
    assert_eq!(owner.handle().snapshot().state.as_ref(), &[78]);
    owner.close().await.unwrap();
    let recovered = query("pending", 1).await.unwrap();
    assert_eq!(recovered["outcome"], "committed");
    assert_eq!(recovered["revision"], 2);
    eprintln!("after receiver recovery and retry: {recovered}; business total=78");

    let mut corrupt = fs::read(&main).unwrap();
    *corrupt.last_mut().unwrap() ^= 1;
    fs::write(&main, &corrupt).unwrap();
    assert!(query("pending", 1)
        .await
        .unwrap_err()
        .contains("corrupt inbox snapshot"));
    assert_eq!(fs::read(&main).unwrap(), corrupt);
}
