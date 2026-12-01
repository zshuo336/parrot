// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_app::durable::inbox::COUNTER;
use parrot_remote::durable::DurableEnvelope;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires PARROT_COHORT_RUNNER built with parrot-app/host and Python 3"]
async fn elected_publish_survives_lost_authority_and_fences_late_delivery() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let candidates = ["controller-a.test", "controller-b.test"];
    let (routes, mut voters, remote, _) =
        singleton::directory_fixture(root, &candidates, &[]).await;
    for name in candidates {
        std::fs::write(root.join(format!("{name}.toml")), format!("[remote.node]\nnode_id={name:?}\nbind='127.0.0.1:0'\nseeds={routes:?}\n[remote.security]\nmode='mtls'\ncert_path={:?}\nkey_path={:?}\nca_path={:?}\n", root.join(format!("{name}.pem")), root.join(format!("{name}.key")), root.join("ca.pem"))).unwrap();
    }
    for (name, n) in [("first", 17u64), ("second", 31u64)] {
        let mut inbox = COUNTER
            .open(&root.join(name).join("source"), name, "/user/orders")
            .await
            .unwrap();
        inbox
            .handle()
            .apply(DurableEnvelope {
                source: "writer".into(),
                session: "session".into(),
                sequence: 1,
                receiver: name.into(),
                path: "/user/orders".into(),
                type_key: "bin:deploy::NInc#v1".into(),
                payload: parrot_api::message::serde_remote_serialize(&n)
                    .unwrap()
                    .into(),
            })
            .await
            .unwrap();
        inbox.close().await.unwrap();
    }
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/check_inbox_election.py");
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
        let mut inbox = COUNTER
            .open(
                &root.join(name).join("target/live/orders"),
                name,
                "/user/orders",
            )
            .await
            .unwrap();
        let state = inbox.handle().snapshot();
        assert_eq!((state.revision, state.streams), (1, 1));
        assert_eq!(state.state.as_ref(), expected.to_le_bytes());
        println!("{name} business value {expected}, revision 1, streams 1");
        inbox.close().await.unwrap();
    }
    for child in &mut voters {
        child.kill().await.unwrap();
    }
    remote.shutdown().await.unwrap();
}
