// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_app::durable::inbox::COUNTER;
use parrot_remote::durable::DurableEnvelope;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires PARROT_COHORT_RUNNER built with parrot-app/host and Python 3"]
async fn elected_publish_survives_lost_authority_and_fences_late_delivery() {
    exercise("check_inbox_election.py", 1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires PARROT_COHORT_RUNNER built with parrot-app/host and Python 3"]
async fn large_managed_cohort_recovers_from_committed_receipt_digests() {
    exercise("check_inbox_election_capacity.py", 10).await;
}

async fn seed(store: &Path, node: &str, path: &str, amount: u64) {
    let mut inbox = COUNTER.open(store, node, path).await.unwrap();
    inbox
        .handle()
        .apply(DurableEnvelope {
            source: "writer".into(),
            session: "session".into(),
            sequence: 1,
            receiver: node.into(),
            path: path.into(),
            type_key: "bin:deploy::NInc#v1".into(),
            payload: parrot_api::message::serde_remote_serialize(&amount)
                .unwrap()
                .into(),
        })
        .await
        .unwrap();
    inbox.close().await.unwrap();
}

async fn exercise(script: &str, count: u64) {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let candidates = ["controller-a.test", "controller-b.test"];
    let (routes, mut voters, remote, _) =
        singleton::directory_fixture(root, &candidates, &[]).await;
    for name in candidates {
        std::fs::write(root.join(format!("{name}.toml")), format!("[remote.node]\nnode_id={name:?}\nbind='127.0.0.1:0'\nseeds={routes:?}\n[remote.security]\nmode='mtls'\ncert_path={:?}\nkey_path={:?}\nca_path={:?}\n", root.join(format!("{name}.pem")), root.join(format!("{name}.key")), root.join("ca.pem"))).unwrap();
    }
    for (name, n) in [("first", 17u64), ("second", 31u64)] {
        for i in 0..count {
            let component = if i == 0 {
                "orders".to_owned()
            } else {
                format!("orders{i}")
            };
            let path = format!("/user/{component}");
            let store = if i == 0 {
                "source".to_owned()
            } else {
                format!("source{i}")
            };
            seed(&root.join(name).join(store), name, &path, n + i).await;
        }
    }
    if count > 1 {
        seed(&root.join("first/alternate"), "first", "/user/orders", 999).await;
    }
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../scripts")
        .join(script);
    let status = Command::new("python3")
        .arg(script)
        .arg(root)
        .arg(std::env::var_os("PARROT_COHORT_RUNNER").unwrap())
        .kill_on_drop(true)
        .status()
        .await
        .unwrap();
    assert!(status.success(), "{status}");
    for (name, expected) in [("first", 17u64), ("second", 31u64)] {
        for i in 0..count {
            let component = if i == 0 {
                "orders".to_owned()
            } else {
                format!("orders{i}")
            };
            let path = format!("/user/{component}");
            let mut inbox = COUNTER
                .open(
                    &root.join(name).join("target/live").join(&component),
                    name,
                    &path,
                )
                .await
                .unwrap();
            let state = inbox.handle().snapshot();
            assert_eq!((state.revision, state.streams), (1, 1));
            let value = expected + i;
            assert_eq!(state.state.as_ref(), value.to_le_bytes());
            if i == 0 {
                println!("{name} business value {value}, revision 1, streams 1");
            } else {
                println!("{name}/{component} value {value}, revision 1, streams 1");
            }
            inbox.close().await.unwrap();
        }
    }
    for child in &mut voters {
        child.kill().await.unwrap();
    }
    remote.shutdown().await.unwrap();
}
