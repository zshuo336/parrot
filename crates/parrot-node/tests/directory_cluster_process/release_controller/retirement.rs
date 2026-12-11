// SPDX-License-Identifier: AGPL-3.0-only
use super::*;

fn ask() -> parrot_node::WasmAsk {
    parrot_node::WasmAsk {
        type_key: "up".into(),
        payload: 7u64.to_le_bytes().to_vec(),
    }
}

pub(super) async fn interrupt(
    remote: &Arc<RemoteActorSystem>,
    directory: &OwnershipClusterClient,
    entries: BTreeMap<String, ComponentAddress>,
    forwarding: partition::Delay,
    start: partition::Delay,
    mut retire: Command,
    resume: Command,
) {
    let entry = entries["beta:/user/entry"].connect(remote).unwrap();
    let (begin, ready) = start.pause();
    let mut controller = retire.spawn().unwrap();
    // The CLI opens its application connections after winning the election.
    tokio::time::timeout(Duration::from_secs(40), ready)
        .await
        .unwrap()
        .unwrap();
    let (deliver, pending) = forwarding.pause();
    let call =
        tokio::spawn(async move { entry.ask(Box::new(ask()), Duration::from_secs(10)).await });
    tokio::time::timeout(Duration::from_secs(3), pending)
        .await
        .unwrap()
        .unwrap();
    begin.send(false).unwrap();
    let peers = WORKERS.map(|node| remote.component_peer(node).unwrap());
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let mut sealed = true;
            for (peer, name) in peers.iter().zip(["alpha", "beta"]) {
                let states = peer.status(&format!("/user/{name}")).await.unwrap();
                sealed &= matches!(states.as_slice(), [s] if s.state == "forwarding_sealed");
            }
            if sealed {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("every source must be sealed before the first component stops");
    assert!(!call.is_finished());
    assert!(controller.try_wait().unwrap().is_none());
    controller.kill().await.unwrap();
    assert_eq!(
        controller.wait().await.unwrap().signal(),
        Some(libc::SIGKILL)
    );
    for key in ["alpha:/user/entry", "beta:/user/entry"] {
        let reply = entries[key]
            .connect(remote)
            .unwrap()
            .ask(Box::new(ask()), Duration::from_secs(1))
            .await;
        assert!(
            matches!(reply, Err(parrot_api::errors::ActorError::ActorNotFound(_))),
            "sealed alias {key}: {reply:?}"
        );
    }
    deliver.send(false).unwrap();
    let reply = call
        .await
        .unwrap()
        .unwrap()
        .downcast::<parrot_node::WasmReply>()
        .unwrap();
    assert_eq!(reply.0, 8u64.to_le_bytes());
    let (_, sealed_record) = record(directory).await;
    assert_eq!(sealed_record["retiring"], true);
    let result = String::from_utf8(invoke(resume, None).await.stdout).unwrap();
    for name in ["alpha", "beta"] {
        assert!(
            result.contains(&format!("retired {name} on {name}.test (1 instances)")),
            "{result}"
        );
    }
    assert_eq!(record(directory).await.1, sealed_record);
    println!("two forwarding sources sealed before stop; new business rejected; SIGKILL; pending request returned 8; successor retired both generations");
}
