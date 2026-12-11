// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_remote::admin_v2::{AdminArtifactRef, AdminInstancePolicy, ComponentDeploy};
use std::time::Duration;
use tokio::time::{sleep, timeout};

const WAIT: Duration = Duration::from_secs(10);

async fn wait_for(path: &Path) {
    timeout(WAIT, async {
        while !path.exists() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("missing {}", path.display()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the Maven test classpath; run make test-jvm-causal"]
async fn standalone_sigterm_unbinds_before_commit_and_waits_for_component_export() {
    let directory = evidence_directory("jvm-graceful-");
    let root = directory.path();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let collector_port = listener.local_addr().unwrap().port();
    let (first, control_persisted) = oneshot::channel();
    let (persisted, subject_persisted) = oneshot::channel();
    let (allow_ack, release) = oneshot::channel();
    let collector = tokio::spawn(collect(
        listener,
        root.join("external.jsonl"),
        first,
        Some(ConfirmationBarrier { persisted, release }),
    ));

    let log_path = root.join("gateway.log");
    let log = File::create(&log_path).unwrap();
    let mut child = tokio::process::Command::new("java")
        .arg("-cp")
        .arg(std::env::var_os("PARROT_JVM_CP").expect("JVM classpath"))
        .args([
            "parrot.protocol.jvm.ParrotGatewayMain",
            "0",
            "node=jvm-causal-gw",
        ])
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let port = timeout(WAIT, async {
        loop {
            let log = std::fs::read_to_string(&log_path).unwrap();
            if let Some(p) = log
                .lines()
                .find_map(|line| line.strip_prefix("PARROT_JVM_PORT="))
            {
                if let Ok(port) = p.parse::<u16>() {
                    break port;
                }
            }
            assert!(child.try_wait().unwrap().is_none(), "{log}");
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("standalone listener");
    let client = connected_client(port).await;
    let paths = client
        .deploy_component(
            "jvm-causal-gw",
            ComponentDeploy {
                name: "context".into(),
                version: "1".into(),
                instances: AdminInstancePolicy::Singleton,
                artifact: AdminArtifactRef::Jvm {
                    main_class: "parrot.protocol.jvm.GracefulExitComponent".into(),
                    coords: None,
                    uri: None,
                },
                config: Some(
                    serde_json::to_vec(&json!({"directory":root,"collector_port":collector_port}))
                        .unwrap(),
                ),
            },
        )
        .await
        .unwrap();
    assert_eq!(paths, ["/user/context"]);
    let actor = client
        .remote_ref("parrot://jvm-causal-gw/jvm/user/context")
        .unwrap();
    let control = ask_with_parent(actor.clone(), 1).await.unwrap();
    timeout(WAIT, control_persisted).await.unwrap().unwrap();
    let subject = tokio::spawn(ask_with_parent(actor, 7));
    wait_for(&root.join("barrier")).await;
    assert!(!subject.is_finished());
    // An unreaped direct child owns this PID through the signal.
    assert_eq!(
        unsafe { libc::kill(child.id().unwrap() as i32, libc::SIGTERM) },
        0
    );
    let error = timeout(WAIT, subject).await.unwrap().unwrap().unwrap_err();
    assert!(
        matches!(&error, ActorError::InternalError(s) if s == "remote connection lost"),
        "{error:?}"
    );
    assert!(client.callbacks.is_empty());
    let ledger = root.join("business.jsonl");
    let before = records(&ledger);
    assert_eq!(before.len(), 3);
    assert_eq!(before[2]["event"], "entered");
    assert_eq!(before[2]["payload"], "07");
    assert!(child.try_wait().unwrap().is_none());
    // Closing separate Netty channels can complete in either order.
    timeout(WAIT, async {
        while tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_ok()
        {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("listener must close while handler is blocked");
    std::fs::write(root.join("release"), b"commit").unwrap();
    timeout(WAIT, subject_persisted).await.unwrap().unwrap();
    wait_for(&root.join("closing")).await;
    assert!(!root.join("retired.json").exists());
    assert!(child.try_wait().unwrap().is_none());
    allow_ack.send(()).unwrap();
    let exit = timeout(WAIT, child.wait()).await.unwrap().unwrap();
    assert_eq!(exit.code(), Some(128 + libc::SIGTERM), "{exit:?}");
    timeout(WAIT, collector).await.unwrap().unwrap();
    client.shutdown().await.unwrap();
    let retired = receipt(&root.join("retired.json")).await;
    assert_eq!(
        retired,
        json!({"success":true,"exported":2,"pending":0,"stopped_without_parent":true})
    );
    let after = records(&ledger);
    assert_eq!(after.len(), 4);
    assert_eq!(&after[..3], before.as_slice());
    let mut committed = before[2].clone();
    committed["event"] = json!("committed");
    assert_eq!(after[3], committed);
    let spans = records(&root.join("external.jsonl"));
    assert_eq!(spans.len(), 2);
    for (i, row) in [&control, &committed].into_iter().enumerate() {
        let id = [1u8, 7][i];
        assert_eq!(row["trace"], format!("{id:02x}").repeat(16));
        assert_eq!(row["parent_span"], format!("{:02x}", id + 1).repeat(8));
        assert_ne!(row["span"], row["parent_span"]);
        assert_eq!(
            spans[i],
            json!({"trace":row["trace"],"span":row["span"],"parent_span":row["parent_span"]})
        );
    }
    std::fs::write(root.join("caller.json"), serde_json::to_vec_pretty(&json!({
        "error":error.to_string(),"exit_code":exit.code(),"pending_callbacks":client.callbacks.len(),
        "business_rows_before_release":before,"listener_closed_before_commit":true,"retirement_waited_for_confirmation":true
    })).unwrap()).unwrap();
}
